//! Microsoft 365 links: one per person, kept as Kubernetes Secrets in the broker's own namespace.
//!
//! The Secret is named `m365-link-<first 20 hex of sha256(oid)>` (the name doesn't reveal whose it
//! is), labelled `botabot.dev/link: m365`, and holds the person's oid, UPN, refresh token (for the
//! Agent ID blueprint, through the link app) and link time. Secrets from before Agent ID
//! (`mail-link-*`) are never read: those people link again.
//!
//! The broker reaches the API server with its pod's service-account token (reread on each call;
//! kubelet rotates it) and CA. Its Role allows only Secrets in its own namespace.
//!
//! Tainted sessions (D1) are Secrets too: `taint-<first 20 hex of sha256(session)>`, labelled
//! `botabot.dev/taint: "true"`, annotated with the session's agent (`botabot.dev/agent`) when
//! known, with no data at all, so nothing of the session is kept. They go when their session is
//! deleted ([`crate::taint::sweep`]); the broker's Role needs `list` on Secrets for that.
//!
//! The embers' records ([`crate::ember_store`]) are `ember-rec-<hash>` objects labelled
//! `botabot.dev/ember-rec: <kind>`: Secrets for the kinds that can hold mail text
//! ([`SECRET_KINDS`]), ConfigMaps for the rest.
//!
//! A taint Secret also counts the session's outbound calls held for the person's OK and what they
//! decided ([`Counts`]): three number annotations (`botabot.dev/held`, `botabot.dev/allowed`,
//! `botabot.dev/denied`), updated with the Secret's `resourceVersion` (`update`), so they survive
//! restarts and go with the taint. Numbers only: never a call's arguments or text.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use connector_core::Secret;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// One person's Microsoft 365 link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Entra object id: who this link belongs to.
    pub oid: String,
    pub upn: String,
    pub refresh_token: Secret,
    /// RFC 3339.
    pub linked_at: String,
}

/// Where links are kept. [`KubeStore`] in the cluster; [`MemoryStore`] in tests.
pub trait LinkStore: Send + Sync + 'static {
    /// The person's link, `None` if they have none.
    fn get(&self, oid: &str) -> impl Future<Output = anyhow::Result<Option<Link>>> + Send;
    /// Creates or replaces the link for `link.oid`.
    fn put(&self, link: &Link) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Removes the person's link; removing none is not an error.
    fn delete(&self, oid: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Marks `session` (of `agent`, `namespace/name`, when known) tainted (D1), for as long as
    /// the session lives; tainting it again is not an error.
    fn taint(&self, session: &str, agent: Option<&str>) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Whether `session` was marked tainted. An error when the store can't tell.
    fn is_tainted(&self, session: &str) -> impl Future<Output = anyhow::Result<bool>> + Send;
    /// Every taint record, for the sweep that removes those of deleted sessions.
    fn taints(&self) -> impl Future<Output = anyhow::Result<Vec<TaintRecord>>> + Send;
    /// Removes the taint record `name` (a [`taint_secret_name`]); removing none is not an error.
    fn untaint(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Adds `add` to `session`'s counts, kept with its taint record. `false` (and nothing stored)
    /// when the session has no taint record.
    fn count(&self, session: &str, add: Counts) -> impl Future<Output = anyhow::Result<bool>> + Send;
    /// `session`'s counts, `None` when it isn't tainted. An error when the store can't tell.
    fn counts(&self, session: &str) -> impl Future<Output = anyhow::Result<Option<Counts>>> + Send;
    /// Creates or replaces the ember record `(kind, id)` ([`crate::ember_store`]): JSON with
    /// nothing secret in it. `kind` is a lowercase word.
    fn put_record(&self, kind: &str, id: &str, record: &Value) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// The ember record `(kind, id)`, `None` if there is none.
    fn get_record(&self, kind: &str, id: &str) -> impl Future<Output = anyhow::Result<Option<Value>>> + Send;
    /// Every ember record of `kind`.
    fn records(&self, kind: &str) -> impl Future<Output = anyhow::Result<Vec<Value>>> + Send;
    /// Every ember record of `kind`, each with its id (for the sweep, [`crate::ember_store::sweep`]).
    fn entries(&self, kind: &str) -> impl Future<Output = anyhow::Result<Vec<(String, Value)>>> + Send;
    /// Removes the ember record `(kind, id)`; removing none is not an error.
    fn delete_record(&self, kind: &str, id: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// The label every ember record's object carries, with its kind as the value.
pub const EMBER_REC_LABEL: &str = "botabot.dev/ember-rec";

/// The ember record kinds that can hold mail text (a shown answer, a card's summary and draft, a
/// request's subject and sender, a message's id): kept as Secrets, which the built-in `view` role
/// can't read. Every other kind (ids, delta links, marks) is a ConfigMap.
pub const SECRET_KINDS: [&str; 4] = ["shown", "card", "request", "message"];

/// Whether records of `kind` are kept as Secrets ([`SECRET_KINDS`]).
pub fn record_is_secret(kind: &str) -> bool {
    SECRET_KINDS.contains(&kind)
}

/// An ember record's object name: a hash of its kind and id (a lowercase word, `/`, the id), so
/// the name reveals neither.
pub fn ember_rec_name(kind: &str, id: &str) -> String {
    format!("ember-rec-{}", &hex::encode(Sha256::digest(format!("{kind}/{id}").as_bytes()))[..20])
}

/// The id and record in an ember record object (a ConfigMap, or a Secret with its data base64),
/// if it is the record `(kind, id)` (or of `kind`, when `id` is `None`): its label, its `kind` and
/// its `id` must all agree.
fn record_from(obj: &Value, kind: &str, id: Option<&str>, secret: bool) -> Option<(String, Value)> {
    let field = |k: &str| -> Option<String> {
        let raw = obj["data"][k].as_str()?;
        if secret { String::from_utf8(STANDARD.decode(raw).ok()?).ok() } else { Some(raw.to_string()) }
    };
    let (got_kind, got_id) = (field("kind")?, field("id")?);
    let ok = obj["metadata"]["labels"][EMBER_REC_LABEL] == kind && got_kind == kind && id.is_none_or(|id| got_id == id);
    let record = ok.then(|| field("record").and_then(|r| serde_json::from_str(&r).ok())).flatten()?;
    Some((got_id, record))
}

/// A tainted session's outbound calls held for the person's OK (each call held, and each call on
/// a `request_approval` card), and how many the person allowed and denied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub held: u64,
    pub allowed: u64,
    pub denied: u64,
}

impl Counts {
    pub fn is_zero(&self) -> bool {
        *self == Counts::default()
    }

    fn plus(self, o: Counts) -> Counts {
        Counts {
            held: self.held.saturating_add(o.held),
            allowed: self.allowed.saturating_add(o.allowed),
            denied: self.denied.saturating_add(o.denied),
        }
    }

    /// From a taint Secret's annotations; a missing or unreadable number is 0.
    fn from_annotations(a: &Value) -> Counts {
        let n = |k: &str| a[k].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
        Counts { held: n(COUNT_HELD), allowed: n(COUNT_ALLOWED), denied: n(COUNT_DENIED) }
    }
}

/// The taint Secret's annotations holding its [`Counts`].
pub const COUNT_HELD: &str = "botabot.dev/held";
pub const COUNT_ALLOWED: &str = "botabot.dev/allowed";
pub const COUNT_DENIED: &str = "botabot.dev/denied";

/// A stored taint: its record's name (a hash of the session), the session's agent when it was
/// recorded, and how old it is (when the store can tell).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaintRecord {
    pub name: String,
    pub agent: Option<String>,
    pub age: Option<Duration>,
}

/// The annotation naming a taint's agent.
pub const TAINT_AGENT: &str = "botabot.dev/agent";

/// The label every taint Secret carries.
pub const TAINT_LABEL: &str = "botabot.dev/taint";

/// The taint Secret's name for a session: a hash, so the name reveals nothing of the session.
pub fn taint_secret_name(session: &str) -> String {
    format!("taint-{}", &hex::encode(Sha256::digest(session.as_bytes()))[..20])
}

/// The Secret's name for a person: a hash, so the name reveals nothing about whose it is.
pub fn secret_name(oid: &str) -> String {
    format!("m365-link-{}", &hex::encode(Sha256::digest(oid.as_bytes()))[..20])
}

const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// Links as Secrets, through the API server's REST interface.
pub struct KubeStore {
    api: String,
    namespace: String,
    token_file: String,
    http: reqwest::Client,
}

impl KubeStore {
    /// `api`: the API server's base URL; `ca_pem`: the CA to trust for it (`None`: the system's).
    pub fn new(api: &str, namespace: &str, token_file: &str, ca_pem: Option<&[u8]>) -> anyhow::Result<KubeStore> {
        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15));
        if let Some(pem) = ca_pem {
            b = b.tls_certs_only(reqwest::Certificate::from_pem_bundle(pem).context("reading the cluster CA")?);
        }
        Ok(KubeStore {
            api: api.trim_end_matches('/').to_string(),
            namespace: namespace.to_string(),
            token_file: token_file.to_string(),
            http: b.build()?,
        })
    }

    /// The pod's own credentials: `KUBERNETES_SERVICE_HOST`/`_PORT`, the service account's token
    /// and CA, and `namespace` (empty: the pod's own namespace).
    pub fn in_cluster(namespace: &str) -> anyhow::Result<KubeStore> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").context("KUBERNETES_SERVICE_HOST is not set")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        let ns = if namespace.is_empty() {
            std::fs::read_to_string(format!("{SA_DIR}/namespace"))
                .context("reading the pod's namespace")?
                .trim()
                .to_string()
        } else {
            namespace.to_string()
        };
        let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).context("reading the cluster CA")?;
        KubeStore::new(&format!("https://{host}:{port}"), &ns, &format!("{SA_DIR}/token"), Some(&ca))
    }

    fn path(&self, name: Option<&str>) -> String {
        self.path_in("secrets", name)
    }

    fn path_in(&self, resource: &str, name: Option<&str>) -> String {
        match name {
            Some(n) => format!("{}/api/v1/namespaces/{}/{resource}/{n}", self.api, self.namespace),
            None => format!("{}/api/v1/namespaces/{}/{resource}", self.api, self.namespace),
        }
    }

    async fn send(&self, method: reqwest::Method, url: &str, body: Option<&Value>) -> anyhow::Result<(u16, Vec<u8>)> {
        let token = std::fs::read_to_string(&self.token_file).context("reading the service-account token")?;
        let bearer =
            Secret::new(token).header_value(Some("Bearer")).ok_or_else(|| anyhow!("unusable service-account token"))?;
        let mut req = self.http.request(method, url).header(reqwest::header::AUTHORIZATION, bearer);
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b.to_string());
        }
        // reqwest's error text names the URL, which carries no secret; never the body.
        let resp = req.send().await.map_err(|e| anyhow!("Kubernetes API: {}", e.without_url()))?;
        let status = resp.status().as_u16();
        let data = crate::identity::read_capped(resp, 1 << 20).await.map_err(|e| anyhow!("Kubernetes API: {e}"))?;
        Ok((status, data))
    }
}

fn secret_body(link: &Link, namespace: &str) -> Value {
    let b64 = |s: &str| STANDARD.encode(s);
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret_name(&link.oid),
            "namespace": namespace,
            "labels": { "botabot.dev/link": "m365", "app.kubernetes.io/managed-by": "ms-broker" },
        },
        "type": "Opaque",
        "data": {
            "oid": b64(&link.oid),
            "upn": b64(&link.upn),
            "refresh_token": b64(link.refresh_token.expose_secret()),
            "linked_at": b64(&link.linked_at),
        },
    })
}

/// A link from a Secret's `data`, which must belong to `oid`.
fn link_from(secret: &Value, oid: &str) -> anyhow::Result<Link> {
    let field = |k: &str| -> anyhow::Result<String> {
        let v = secret["data"][k].as_str().ok_or_else(|| anyhow!("Microsoft 365 link has no {k}"))?;
        let bytes = STANDARD.decode(v).map_err(|_| anyhow!("Microsoft 365 link's {k} is not base64"))?;
        String::from_utf8(bytes).map_err(|_| anyhow!("Microsoft 365 link's {k} is not text"))
    };
    let link = Link {
        oid: field("oid")?,
        upn: field("upn").unwrap_or_default(),
        refresh_token: Secret::new(field("refresh_token")?),
        linked_at: field("linked_at").unwrap_or_default(),
    };
    if link.oid != oid {
        bail!("the stored Microsoft 365 link belongs to someone else");
    }
    if link.refresh_token.is_empty() {
        bail!("the stored Microsoft 365 link has no refresh token");
    }
    Ok(link)
}

impl LinkStore for KubeStore {
    async fn get(&self, oid: &str) -> anyhow::Result<Option<Link>> {
        let (status, data) = self.send(reqwest::Method::GET, &self.path(Some(&secret_name(oid))), None).await?;
        match status {
            404 => Ok(None),
            200 => {
                let secret: Value = serde_json::from_slice(&data).context("reading Microsoft 365 link")?;
                link_from(&secret, oid).map(Some)
            }
            s => bail!("reading Microsoft 365 link: HTTP {s}"),
        }
    }

    async fn put(&self, link: &Link) -> anyhow::Result<()> {
        let body = secret_body(link, &self.namespace);
        let (mut status, _) =
            self.send(reqwest::Method::PUT, &self.path(Some(&secret_name(&link.oid))), Some(&body)).await?;
        if status == 404 {
            (status, _) = self.send(reqwest::Method::POST, &self.path(None), Some(&body)).await?;
        }
        if status >= 300 {
            bail!("saving Microsoft 365 link: HTTP {status}");
        }
        Ok(())
    }

    async fn delete(&self, oid: &str) -> anyhow::Result<()> {
        let (status, _) = self.send(reqwest::Method::DELETE, &self.path(Some(&secret_name(oid))), None).await?;
        if status >= 300 && status != 404 {
            bail!("deleting Microsoft 365 link: HTTP {status}");
        }
        Ok(())
    }

    async fn taint(&self, session: &str, agent: Option<&str>) -> anyhow::Result<()> {
        let mut body = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": taint_secret_name(session),
                "namespace": self.namespace,
                "labels": { TAINT_LABEL: "true", "app.kubernetes.io/managed-by": "ms-broker" },
            },
            "type": "Opaque",
        });
        if let Some(a) = agent {
            body["metadata"]["annotations"] = json!({ TAINT_AGENT: a });
        }
        let (status, _) = self.send(reqwest::Method::POST, &self.path(None), Some(&body)).await?;
        // 409: already tainted.
        if status >= 300 && status != 409 {
            bail!("saving taint: HTTP {status}");
        }
        Ok(())
    }

    async fn is_tainted(&self, session: &str) -> anyhow::Result<bool> {
        Ok(self.taint_secret(session).await?.is_some())
    }

    async fn taints(&self) -> anyhow::Result<Vec<TaintRecord>> {
        let selector: String = url::form_urlencoded::byte_serialize(format!("{TAINT_LABEL}=true").as_bytes()).collect();
        let (status, data) =
            self.send(reqwest::Method::GET, &format!("{}?labelSelector={selector}", self.path(None)), None).await?;
        if status != 200 {
            bail!("listing taints: HTTP {status}");
        }
        let list: Value = serde_json::from_slice(&data).context("reading taints")?;
        let now = time::OffsetDateTime::now_utc();
        Ok(list["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|s| s["metadata"]["labels"][TAINT_LABEL] == "true")
            .filter_map(|s| {
                let m = &s["metadata"];
                let name = m["name"].as_str().filter(|n| n.starts_with("taint-"))?.to_string();
                let agent = m["annotations"][TAINT_AGENT].as_str().map(String::from);
                let age = m["creationTimestamp"]
                    .as_str()
                    .and_then(|t| time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok())
                    .and_then(|t| Duration::try_from(now - t).ok());
                Some(TaintRecord { name, agent, age })
            })
            .collect())
    }

    async fn untaint(&self, name: &str) -> anyhow::Result<()> {
        if !name.starts_with("taint-") || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            bail!("not a taint record: {name}");
        }
        let (status, _) = self.send(reqwest::Method::DELETE, &self.path(Some(name)), None).await?;
        if status >= 300 && status != 404 {
            bail!("removing taint: HTTP {status}");
        }
        Ok(())
    }

    async fn count(&self, session: &str, add: Counts) -> anyhow::Result<bool> {
        let url = self.path(Some(&taint_secret_name(session)));
        // Read, add, write back with the read's resourceVersion: a write in between is a 409,
        // and the whole step is tried again.
        for _ in 0..20 {
            let Some(mut secret) = self.taint_secret(session).await? else { return Ok(false) };
            let now = Counts::from_annotations(&secret["metadata"]["annotations"]).plus(add);
            let a = &mut secret["metadata"]["annotations"];
            if !a.is_object() {
                *a = json!({});
            }
            for (k, v) in [(COUNT_HELD, now.held), (COUNT_ALLOWED, now.allowed), (COUNT_DENIED, now.denied)] {
                a[k] = json!(v.to_string());
            }
            match self.send(reqwest::Method::PUT, &url, Some(&secret)).await?.0 {
                409 => continue,
                404 => return Ok(false),
                s if s >= 300 => bail!("saving counts: HTTP {s}"),
                _ => return Ok(true),
            }
        }
        bail!("saving counts: the taint record kept changing")
    }

    async fn counts(&self, session: &str) -> anyhow::Result<Option<Counts>> {
        Ok(self.taint_secret(session).await?.map(|s| Counts::from_annotations(&s["metadata"]["annotations"])))
    }

    async fn put_record(&self, kind: &str, id: &str, record: &Value) -> anyhow::Result<()> {
        let name = ember_rec_name(kind, id);
        let secret = record_is_secret(kind);
        let metadata = json!({
            "name": name,
            "namespace": self.namespace,
            "labels": { EMBER_REC_LABEL: kind, "app.kubernetes.io/managed-by": "ms-broker" },
        });
        let record = record.to_string();
        let body = if secret {
            let b64 = |s: &str| STANDARD.encode(s);
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": metadata,
                "type": "Opaque",
                "data": { "kind": b64(kind), "id": b64(id), "record": b64(&record) },
            })
        } else {
            json!({
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": metadata,
                "data": { "kind": kind, "id": id, "record": record },
            })
        };
        let resource = record_resource(kind);
        let url = self.path_in(resource, Some(&name));
        let (mut status, _) = self.send(reqwest::Method::PUT, &url, Some(&body)).await?;
        if status == 404 {
            (status, _) = self.send(reqwest::Method::POST, &self.path_in(resource, None), Some(&body)).await?;
        }
        if status >= 300 {
            bail!("saving ember {kind}: HTTP {status}");
        }
        Ok(())
    }

    async fn get_record(&self, kind: &str, id: &str) -> anyhow::Result<Option<Value>> {
        let url = self.path_in(record_resource(kind), Some(&ember_rec_name(kind, id)));
        let (status, data) = self.send(reqwest::Method::GET, &url, None).await?;
        match status {
            404 => Ok(None),
            200 => {
                let obj: Value = serde_json::from_slice(&data).with_context(|| format!("reading ember {kind}"))?;
                Ok(record_from(&obj, kind, Some(id), record_is_secret(kind)).map(|(_, r)| r))
            }
            s => bail!("reading ember {kind}: HTTP {s}"),
        }
    }

    async fn records(&self, kind: &str) -> anyhow::Result<Vec<Value>> {
        Ok(self.entries(kind).await?.into_iter().map(|(_, r)| r).collect())
    }

    async fn entries(&self, kind: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let selector: String =
            url::form_urlencoded::byte_serialize(format!("{EMBER_REC_LABEL}={kind}").as_bytes()).collect();
        let url = format!("{}?labelSelector={selector}", self.path_in(record_resource(kind), None));
        let (status, data) = self.send(reqwest::Method::GET, &url, None).await?;
        if status != 200 {
            bail!("listing ember {kind}s: HTTP {status}");
        }
        let list: Value = serde_json::from_slice(&data).with_context(|| format!("reading ember {kind}s"))?;
        let secret = record_is_secret(kind);
        Ok(list["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|obj| record_from(obj, kind, None, secret))
            .collect())
    }

    async fn delete_record(&self, kind: &str, id: &str) -> anyhow::Result<()> {
        let url = self.path_in(record_resource(kind), Some(&ember_rec_name(kind, id)));
        let (status, _) = self.send(reqwest::Method::DELETE, &url, None).await?;
        if status >= 300 && status != 404 {
            bail!("removing ember {kind}: HTTP {status}");
        }
        Ok(())
    }
}

/// Where records of `kind` are kept: `secrets` or `configmaps`.
fn record_resource(kind: &str) -> &'static str {
    if record_is_secret(kind) { "secrets" } else { "configmaps" }
}

impl KubeStore {
    /// `session`'s taint Secret, `None` when there is none (or one under its name that isn't a
    /// taint).
    async fn taint_secret(&self, session: &str) -> anyhow::Result<Option<Value>> {
        let (status, data) =
            self.send(reqwest::Method::GET, &self.path(Some(&taint_secret_name(session))), None).await?;
        match status {
            404 => Ok(None),
            200 => {
                let secret: Value = serde_json::from_slice(&data).context("reading taint")?;
                Ok((secret["metadata"]["labels"][TAINT_LABEL] == "true").then_some(secret))
            }
            s => bail!("reading taint: HTTP {s}"),
        }
    }
}

/// Links in memory: for tests, and for running the broker on a laptop.
#[derive(Default)]
pub struct MemoryStore {
    links: Mutex<HashMap<String, Link>>,
    /// session -> its agent, if known, when it was tainted, and its counts.
    tainted: Mutex<HashMap<String, MemoryTaint>>,
    /// (kind, id) -> ember record.
    records: Mutex<HashMap<(String, String), Value>>,
}

/// A taint in [`MemoryStore`]: the session's agent, when it was tainted, its counts.
type MemoryTaint = (Option<String>, std::time::Instant, Counts);

impl LinkStore for MemoryStore {
    async fn get(&self, oid: &str) -> anyhow::Result<Option<Link>> {
        Ok(self.links.lock().unwrap().get(oid).cloned())
    }
    async fn put(&self, link: &Link) -> anyhow::Result<()> {
        self.links.lock().unwrap().insert(link.oid.clone(), link.clone());
        Ok(())
    }
    async fn delete(&self, oid: &str) -> anyhow::Result<()> {
        self.links.lock().unwrap().remove(oid);
        Ok(())
    }
    async fn taint(&self, session: &str, agent: Option<&str>) -> anyhow::Result<()> {
        self.tainted
            .lock()
            .unwrap()
            .entry(session.to_string())
            .or_insert_with(|| (agent.map(String::from), std::time::Instant::now(), Counts::default()));
        Ok(())
    }
    async fn is_tainted(&self, session: &str) -> anyhow::Result<bool> {
        Ok(self.tainted.lock().unwrap().contains_key(session))
    }
    async fn taints(&self) -> anyhow::Result<Vec<TaintRecord>> {
        Ok(self
            .tainted
            .lock()
            .unwrap()
            .iter()
            .map(|(s, (a, at, _))| TaintRecord {
                name: taint_secret_name(s),
                agent: a.clone(),
                age: Some(at.elapsed()),
            })
            .collect())
    }
    async fn untaint(&self, name: &str) -> anyhow::Result<()> {
        self.tainted.lock().unwrap().retain(|s, _| taint_secret_name(s) != name);
        Ok(())
    }
    async fn count(&self, session: &str, add: Counts) -> anyhow::Result<bool> {
        Ok(self.tainted.lock().unwrap().get_mut(session).map(|(_, _, c)| *c = c.plus(add)).is_some())
    }
    async fn counts(&self, session: &str) -> anyhow::Result<Option<Counts>> {
        Ok(self.tainted.lock().unwrap().get(session).map(|(_, _, c)| *c))
    }
    async fn put_record(&self, kind: &str, id: &str, record: &Value) -> anyhow::Result<()> {
        self.records.lock().unwrap().insert((kind.to_string(), id.to_string()), record.clone());
        Ok(())
    }
    async fn get_record(&self, kind: &str, id: &str) -> anyhow::Result<Option<Value>> {
        Ok(self.records.lock().unwrap().get(&(kind.to_string(), id.to_string())).cloned())
    }
    async fn records(&self, kind: &str) -> anyhow::Result<Vec<Value>> {
        Ok(self.records.lock().unwrap().iter().filter(|((k, _), _)| k == kind).map(|(_, v)| v.clone()).collect())
    }
    async fn entries(&self, kind: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let records = self.records.lock().unwrap();
        Ok(records.iter().filter(|((k, _), _)| k == kind).map(|((_, id), v)| (id.clone(), v.clone())).collect())
    }
    async fn delete_record(&self, kind: &str, id: &str) -> anyhow::Result<()> {
        self.records.lock().unwrap().remove(&(kind.to_string(), id.to_string()));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn store_secret_name_is_stable_and_hides_oid() {
        let oid = "7d3c2a51-1111-2222-3333-444455556666";
        let name = secret_name(oid);
        assert_eq!(name, secret_name(oid), "not stable");
        let want = format!("m365-link-{}", &hex::encode(Sha256::digest(oid.as_bytes()))[..20]);
        assert_eq!(name, want);
        assert_eq!(name.len(), "m365-link-".len() + 20);
        assert!(!name.contains("7d3c2a51") && !name.contains(oid));
        assert_ne!(name, secret_name("another-oid"));
        // A valid Kubernetes object name: lowercase alphanumerics and '-'.
        assert!(name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    fn link(oid: &str, rt: &str) -> Link {
        Link {
            oid: oid.into(),
            upn: format!("{oid}@example.com"),
            refresh_token: Secret::new(rt.into()),
            linked_at: "2026-12-14T00:00:00Z".into(),
        }
    }

    #[test]
    fn link_debug_hides_the_refresh_token() {
        assert!(!format!("{:?}", link("o", "rt-secret-1")).contains("rt-secret-1"));
    }

    #[tokio::test]
    async fn memory_store_roundtrip() {
        let s = MemoryStore::default();
        assert!(s.get("a").await.unwrap().is_none());
        s.put(&link("a", "rt-a")).await.unwrap();
        assert_eq!(s.get("a").await.unwrap().unwrap().refresh_token.expose_secret(), "rt-a");
        assert!(s.get("b").await.unwrap().is_none());
        s.delete("a").await.unwrap();
        assert!(s.get("a").await.unwrap().is_none());
        s.delete("a").await.unwrap(); // deleting nothing is fine
    }

    #[test]
    fn taint_secret_name_hides_the_session() {
        let name = taint_secret_name("session-1");
        assert_eq!(name, format!("taint-{}", &hex::encode(Sha256::digest(b"session-1"))[..20]));
        assert!(!name.contains("session-1"));
        assert_ne!(name, taint_secret_name("session-2"));
        assert_ne!(name, secret_name("session-1"));
    }

    #[tokio::test]
    async fn memory_store_taints() {
        let s = MemoryStore::default();
        assert!(!s.is_tainted("s1").await.unwrap());
        s.taint("s1", Some("kagent/assistant")).await.unwrap();
        s.taint("s1", None).await.unwrap();
        let listed = s.taints().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].name.as_str(), listed[0].agent.as_deref()),
            (taint_secret_name("s1").as_str(), Some("kagent/assistant"))
        );
        s.untaint(&taint_secret_name("s1")).await.unwrap();
        assert!(!s.is_tainted("s1").await.unwrap());
        s.taint("s1", None).await.unwrap();
        assert!(s.is_tainted("s1").await.unwrap());
        assert!(!s.is_tainted("s2").await.unwrap());
        // A taint isn't a link.
        assert!(s.get("s1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn memory_store_counts() {
        let s = MemoryStore::default();
        // No record: nothing counted, nothing created.
        assert!(!s.count("s1", Counts { held: 1, ..Counts::default() }).await.unwrap());
        assert_eq!(s.counts("s1").await.unwrap(), None);
        assert!(!s.is_tainted("s1").await.unwrap());
        s.taint("s1", None).await.unwrap();
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts::default()));
        assert!(s.count("s1", Counts { held: 2, ..Counts::default() }).await.unwrap());
        assert!(s.count("s1", Counts { allowed: 1, denied: 1, ..Counts::default() }).await.unwrap());
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts { held: 2, allowed: 1, denied: 1 }));
        // Tainting again keeps the counts.
        s.taint("s1", Some("kagent/assistant")).await.unwrap();
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts { held: 2, allowed: 1, denied: 1 }));
    }

    #[tokio::test]
    async fn kube_store_counts() {
        let (api, secrets, _) = fake_api().await;
        let dir = std::env::temp_dir().join(format!("ms-broker-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("sa-token-4");
        std::fs::write(&token_file, "kube-sa").unwrap();
        let s = KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap();
        // No record: nothing counted, nothing created.
        assert!(!s.count("s1", Counts { held: 1, ..Counts::default() }).await.unwrap());
        assert_eq!(s.counts("s1").await.unwrap(), None);
        assert!(secrets.lock().unwrap().is_empty());

        s.taint("s1", Some("kagent/assistant")).await.unwrap();
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts::default()));
        assert!(s.count("s1", Counts { held: 3, ..Counts::default() }).await.unwrap());
        assert!(s.count("s1", Counts { allowed: 1, ..Counts::default() }).await.unwrap());
        assert!(s.count("s1", Counts { denied: 2, ..Counts::default() }).await.unwrap());
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts { held: 3, allowed: 1, denied: 2 }));

        // Stored as three number annotations on the taint Secret, which is still a taint (label,
        // agent) with no data.
        let stored = secrets.lock().unwrap().get(&taint_secret_name("s1")).cloned().unwrap();
        let a = &stored["metadata"]["annotations"];
        assert_eq!((a["botabot.dev/held"].as_str(), a["botabot.dev/allowed"].as_str()), (Some("3"), Some("1")));
        assert_eq!(a["botabot.dev/denied"], "2");
        assert_eq!(a[TAINT_AGENT], "kagent/assistant");
        assert_eq!(stored["metadata"]["labels"][TAINT_LABEL], "true");
        assert!(stored.get("data").is_none_or(Value::is_null), "{stored}");
        assert!(s.is_tainted("s1").await.unwrap());

        // Writes at once: none lost (each retries on the resourceVersion conflict).
        let s = std::sync::Arc::new(s);
        let writes: Vec<_> = (0..8)
            .map(|_| {
                let s = s.clone();
                tokio::spawn(async move { s.count("s1", Counts { held: 1, ..Counts::default() }).await.unwrap() })
            })
            .collect();
        for w in writes {
            assert!(w.await.unwrap());
        }
        assert_eq!(s.counts("s1").await.unwrap(), Some(Counts { held: 11, allowed: 1, denied: 2 }));

        // A Secret under that name without the label isn't a taint: no counts, none added.
        let mut other = stored.clone();
        other["metadata"]["labels"] = json!({});
        secrets.lock().unwrap().insert(taint_secret_name("s3"), other);
        assert_eq!(s.counts("s3").await.unwrap(), None);
        assert!(!s.count("s3", Counts { held: 1, ..Counts::default() }).await.unwrap());

        // Unreachable: an error, never zeros.
        let down = KubeStore::new("http://127.0.0.1:9", "mail", token_file.to_str().unwrap(), None).unwrap();
        assert!(down.counts("s1").await.is_err());
        assert!(down.count("s1", Counts { held: 1, ..Counts::default() }).await.is_err());
    }

    #[tokio::test]
    async fn kube_store_taints() {
        let (api, secrets, _) = fake_api().await;
        let dir = std::env::temp_dir().join(format!("ms-broker-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("sa-token-3");
        std::fs::write(&token_file, "kube-sa").unwrap();
        let s = KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap();
        assert!(!s.is_tainted("s1").await.unwrap());
        s.taint("s1", Some("kagent/assistant")).await.unwrap();
        s.taint("s1", Some("kagent/assistant")).await.unwrap(); // already there: fine
        assert!(s.is_tainted("s1").await.unwrap());
        assert!(!s.is_tainted("s2").await.unwrap());
        let stored = secrets.lock().unwrap().get(&taint_secret_name("s1")).cloned().unwrap();
        assert_eq!(stored["metadata"]["labels"]["botabot.dev/taint"], "true");
        assert_eq!(stored["metadata"]["annotations"]["botabot.dev/agent"], "kagent/assistant");
        // Listed (by label, with its agent and age), and removable by name.
        s.taint("s2", None).await.unwrap();
        secrets.lock().unwrap().insert(
            "m365-link-x".into(),
            json!({"metadata": {"name": "m365-link-x", "labels": {"botabot.dev/link": "m365"}}}),
        );
        let mut listed = s.taints().await.unwrap();
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        let mut want = vec![(taint_secret_name("s1"), Some("kagent/assistant")), (taint_secret_name("s2"), None)];
        want.sort();
        assert_eq!(listed.iter().map(|t| (t.name.clone(), t.agent.as_deref())).collect::<Vec<_>>(), want);
        assert!(listed.iter().all(|t| t.age.is_some_and(|a| a < Duration::from_secs(60))), "{listed:?}");
        s.untaint(&taint_secret_name("s2")).await.unwrap();
        s.untaint(&taint_secret_name("s2")).await.unwrap(); // gone already: fine
        assert!(!s.is_tainted("s2").await.unwrap());
        assert!(secrets.lock().unwrap().contains_key("m365-link-x"), "only taints are removed");
        // Only a taint-… name is ever removed.
        assert!(s.untaint("m365-link-x").await.is_err());
        // A Secret under that name without the label isn't a taint.
        let mut other = stored.clone();
        other["metadata"]["labels"] = json!({});
        secrets.lock().unwrap().insert(taint_secret_name("s3"), other);
        assert!(!s.is_tainted("s3").await.unwrap());
        // Unreachable: an error, never "not tainted".
        let down = KubeStore::new("http://127.0.0.1:9", "mail", token_file.to_str().unwrap(), None).unwrap();
        assert!(down.is_tainted("s1").await.is_err());
        assert!(down.taint("s1", None).await.is_err());
        assert!(down.taints().await.is_err());
    }

    /// A fake API server holding Secrets and ConfigMaps in one namespace (`mail`); records each
    /// request's method, path and Authorization header. The map holds Secrets by name and
    /// ConfigMaps as `configmaps/<name>`.
    pub(crate) async fn fake_api() -> (String, Arc<Mutex<HashMap<String, Value>>>, Arc<Mutex<Vec<String>>>) {
        let secrets = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let saw = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = axum::Router::new().fallback({
            let (secrets, saw) = (secrets.clone(), saw.clone());
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let (secrets, saw) = (secrets.clone(), saw.clone());
                async move {
                    let auth = headers.get("authorization").map(|v| v.to_str().unwrap().to_string());
                    saw.lock().unwrap().push(format!("{method} {} {}", uri.path(), auth.unwrap_or_default()));
                    let path = uri.path();
                    // Secrets are kept by name, ConfigMaps by `configmaps/<name>`.
                    let (rest, kind) = match path.strip_prefix("/api/v1/namespaces/mail/secrets") {
                        Some(rest) => (rest, ""),
                        None => match path.strip_prefix("/api/v1/namespaces/mail/configmaps") {
                            Some(rest) => (rest, "configmaps/"),
                            None => return (StatusCode::NOT_FOUND, axum::Json(json!({}))),
                        },
                    };
                    let bare = rest.trim_start_matches('/').to_string();
                    let name = if bare.is_empty() { String::new() } else { format!("{kind}{bare}") };
                    let mut map = secrets.lock().unwrap();
                    match method {
                        Method::GET if name.is_empty() => {
                            let selector = uri.query().unwrap_or("").replace("%2F", "/").replace("%3D", "=");
                            let (k, v) = selector
                                .strip_prefix("labelSelector=")
                                .and_then(|l| l.split_once('='))
                                .unwrap_or(("", ""));
                            let items: Vec<Value> = map
                                .iter()
                                .filter(|(n, _)| n.starts_with("configmaps/") == !kind.is_empty())
                                .map(|(_, s)| s)
                                .filter(|s| k.is_empty() || s["metadata"]["labels"][k] == v)
                                .cloned()
                                .collect();
                            (StatusCode::OK, axum::Json(json!({"items": items})))
                        }
                        Method::GET => match map.get(&name) {
                            Some(v) => (StatusCode::OK, axum::Json(v.clone())),
                            None => (StatusCode::NOT_FOUND, axum::Json(json!({"reason": "NotFound"}))),
                        },
                        Method::PUT => {
                            if !map.contains_key(&name) {
                                return (StatusCode::NOT_FOUND, axum::Json(json!({"reason": "NotFound"})));
                            }
                            let mut v: Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(v["metadata"]["name"], json!(bare));
                            // As the API server: a stale resourceVersion is a conflict.
                            let now = map[&name]["metadata"]["resourceVersion"].as_str().unwrap_or("0").to_string();
                            if v["metadata"]["resourceVersion"].as_str().is_some_and(|rv| rv != now) {
                                return (StatusCode::CONFLICT, axum::Json(json!({"reason": "Conflict"})));
                            }
                            v["metadata"]["resourceVersion"] = json!((now.parse::<u64>().unwrap_or(0) + 1).to_string());
                            map.insert(name, v.clone());
                            (StatusCode::OK, axum::Json(v))
                        }
                        Method::POST => {
                            let mut v: Value = serde_json::from_slice(&body).unwrap();
                            v["metadata"]["resourceVersion"] = json!("1");
                            v["metadata"]["creationTimestamp"] = json!(
                                time::OffsetDateTime::now_utc()
                                    .format(&time::format_description::well_known::Rfc3339)
                                    .unwrap()
                            );
                            let name = format!("{kind}{}", v["metadata"]["name"].as_str().unwrap());
                            if map.contains_key(&name) {
                                return (StatusCode::CONFLICT, axum::Json(json!({"reason": "AlreadyExists"})));
                            }
                            map.insert(name, v.clone());
                            (StatusCode::CREATED, axum::Json(v))
                        }
                        Method::DELETE => match map.remove(&name) {
                            Some(_) => (StatusCode::OK, axum::Json(json!({}))),
                            None => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
                        },
                        _ => (StatusCode::METHOD_NOT_ALLOWED, axum::Json(json!({}))),
                    }
                }
            }
        });
        (testutil::spawn(app).await, secrets, saw)
    }

    #[tokio::test]
    async fn kube_store_roundtrip() {
        testutil::log_lines();
        let (api, secrets, saw) = fake_api().await;
        let dir = std::env::temp_dir().join(format!("ms-broker-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("sa-token");
        std::fs::write(&token_file, "kube-sa\n").unwrap();
        let s = KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap();

        assert!(s.get("oid-a").await.unwrap().is_none());
        s.put(&link("oid-a", "rt-a")).await.unwrap(); // PUT 404, then POST
        s.put(&link("oid-a", "rt-a2")).await.unwrap(); // PUT replaces
        let got = s.get("oid-a").await.unwrap().unwrap();
        assert_eq!((got.oid.as_str(), got.upn.as_str()), ("oid-a", "oid-a@example.com"));
        assert_eq!(got.refresh_token.expose_secret(), "rt-a2");
        assert_eq!(got.linked_at, "2026-12-14T00:00:00Z");
        assert!(s.get("oid-b").await.unwrap().is_none());

        // What's stored: the label, the name, base64 data, and no oid in the metadata.
        let stored = secrets.lock().unwrap().get(&secret_name("oid-a")).cloned().unwrap();
        assert_eq!(stored["metadata"]["labels"]["botabot.dev/link"], "m365");
        assert_eq!(stored["type"], "Opaque");
        assert!(!stored["metadata"].to_string().contains("oid-a"));
        assert!(!stored.to_string().contains("rt-a2"), "refresh token not base64-encoded in data");

        // A Secret under A's name that holds someone else's link is refused, never returned.
        let mut forged = stored.clone();
        forged["data"]["oid"] = json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "oid-b"));
        secrets.lock().unwrap().insert(secret_name("oid-a"), forged);
        assert!(s.get("oid-a").await.is_err());

        s.delete("oid-a").await.unwrap();
        assert!(s.get("oid-a").await.unwrap().is_none());
        s.delete("oid-a").await.unwrap(); // 404 is fine

        // A link from before Agent ID (`mail-link-*`) is never read: the person links again.
        let mut old = stored.clone();
        let old_name = format!("mail-link-{}", &hex::encode(Sha256::digest(b"oid-a"))[..20]);
        old["metadata"]["name"] = json!(old_name);
        secrets.lock().unwrap().insert(old_name, old);
        assert!(s.get("oid-a").await.unwrap().is_none());

        let logged = testutil::log_lines();
        assert!(!logged.iter().any(|l| l.contains("rt-a2") || l.contains("kube-sa")), "a secret was logged");
        let saw = saw.lock().unwrap().clone();
        assert!(saw.iter().all(|l| l.ends_with("Bearer kube-sa")), "{saw:?}");
        assert!(saw.iter().any(|l| l.starts_with("POST /api/v1/namespaces/mail/secrets ")), "{saw:?}");
    }

    #[tokio::test]
    async fn kube_store_errors_name_no_secret() {
        let dir = std::env::temp_dir().join(format!("ms-broker-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("sa-token-2");
        std::fs::write(&token_file, "kube-sa").unwrap();
        let s = KubeStore::new("http://127.0.0.1:9", "mail", token_file.to_str().unwrap(), None).unwrap();
        let e = s.put(&link("oid-a", "rt-zzz")).await.unwrap_err().to_string();
        assert!(!e.contains("rt-zzz") && !e.contains("kube-sa"), "{e}");
    }
}
