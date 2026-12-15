//! Where each parent conversation's child conversations are remembered, so a restart of
//! delegate-mcp doesn't start the coder (or mail) afresh: one ConfigMap per parent (person, caller,
//! session) in delegate-mcp's own namespace, holding only ids — `data` maps each target
//! (`kagent.coder` for `kagent/coder`) to `<child context id> <binding>`, the binding being a hash
//! of (person, caller, parent session, target) that [`KubeChildren::get`] checks, so an entry
//! copied to another parent's ConfigMap (or another target's key) is discarded, not used. The
//! ConfigMap's name is a hash of the person, caller and session, so none is spelled out; the annotation
//! `botabot.dev/last-used` (Unix seconds) drives [`KubeChildren::sweep`], which removes a parent
//! idle longer than kagent keeps an idle session (7 days).
//!
//! Every error here is the caller's to ignore: a failed read means a new child conversation, a
//! failed write means the next restart forgets it ("fail open to a new conversation").

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow, bail};
use connector_core::Secret;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Each delegate-mcp ConfigMap carries this label.
pub const LABEL: &str = "botabot.dev/delegate-children";
/// When the parent last asked a child (Unix seconds).
pub const LAST_USED: &str = "botabot.dev/last-used";
/// kagent drops a session after 7 days idle; a parent idle that long has no children worth keeping.
pub const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// Hex SHA-256 of the parts, each followed by NUL.
fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The ConfigMap name for a parent: `delegate-children-` and 40 hex characters of
/// SHA-256(person, caller, session).
pub fn name(person: &str, caller: &str, session: &str) -> String {
    format!("delegate-children-{}", &digest(&[person, caller, session])[..40])
}

/// What a remembered child is bound to: SHA-256 of (`bind`, person, caller, session, target).
pub fn binding(person: &str, caller: &str, session: &str, target: &str) -> String {
    digest(&["bind", person, caller, session, target])
}

/// Who a child conversation belongs to: the person (their token's `oid`), the calling agent, the
/// parent session and the target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Parent {
    pub person: String,
    pub caller: String,
    pub session: String,
    pub target: String,
}

impl Parent {
    fn name(&self) -> String {
        name(&self.person, &self.caller, &self.session)
    }
    fn binding(&self) -> String {
        binding(&self.person, &self.caller, &self.session, &self.target)
    }
}

/// A target as a ConfigMap data key: `kagent/coder` → `kagent.coder` (agent refs are
/// `[a-z0-9-]/[a-z0-9-]`, so the dot can't be ambiguous).
pub fn key(target: &str) -> String {
    target.replace('/', ".")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// The ConfigMaps, through the API server's REST interface, with the pod's own service account
/// (a Role allowing ConfigMaps in this namespace only; lab/cluster/delegate.yaml).
pub struct KubeChildren {
    api: String,
    namespace: String,
    token_file: String,
    http: reqwest::Client,
}

impl KubeChildren {
    /// `api`: the API server's base URL; `ca_pem`: the CA to trust for it (`None`: the system's).
    pub fn new(api: &str, namespace: &str, token_file: &str, ca_pem: Option<&[u8]>) -> anyhow::Result<KubeChildren> {
        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5));
        if let Some(pem) = ca_pem {
            b = b.tls_certs_only(reqwest::Certificate::from_pem_bundle(pem).context("reading the cluster CA")?);
        }
        Ok(KubeChildren {
            api: api.trim_end_matches('/').to_string(),
            namespace: namespace.to_string(),
            token_file: token_file.to_string(),
            http: b.build()?,
        })
    }

    /// The pod's own credentials and namespace.
    pub fn in_cluster() -> anyhow::Result<KubeChildren> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").context("KUBERNETES_SERVICE_HOST is not set")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        let ns = std::fs::read_to_string(format!("{SA_DIR}/namespace")).context("reading the pod's namespace")?;
        let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).context("reading the cluster CA")?;
        KubeChildren::new(&format!("https://{host}:{port}"), ns.trim(), &format!("{SA_DIR}/token"), Some(&ca))
    }

    fn path(&self, name: Option<&str>) -> String {
        match name {
            Some(n) => format!("{}/api/v1/namespaces/{}/configmaps/{n}", self.api, self.namespace),
            None => format!("{}/api/v1/namespaces/{}/configmaps", self.api, self.namespace),
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<(&str, &Value)>,
    ) -> anyhow::Result<(u16, Value)> {
        let token = std::fs::read_to_string(&self.token_file).context("reading the service-account token")?;
        let bearer = Secret::new(token.trim().to_string())
            .header_value(Some("Bearer"))
            .ok_or_else(|| anyhow!("unusable service-account token"))?;
        let mut req = self.http.request(method, url).header(reqwest::header::AUTHORIZATION, bearer);
        if let Some((ct, b)) = body {
            req = req.header("content-type", ct).body(b.to_string());
        }
        let resp = req.send().await.map_err(|e| anyhow!("Kubernetes API: {}", e.without_url()))?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| anyhow!("Kubernetes API: {}", e.without_url()))?;
        if bytes.len() > 4 << 20 {
            bail!("Kubernetes API: answer too large");
        }
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    /// The child context remembered for `parent`, if one is, and its binding matches (an entry
    /// that doesn't is reported as an error and not used). A ConfigMap without delegate-mcp's
    /// label isn't read.
    pub async fn get(&self, parent: &Parent) -> anyhow::Result<Option<String>> {
        let (status, cm) = self.send(reqwest::Method::GET, &self.path(Some(&parent.name())), None).await?;
        match status {
            404 => return Ok(None),
            200 => {}
            s => bail!("reading the child conversations: HTTP {s}"),
        }
        if cm["metadata"]["labels"][LABEL] != "true" {
            bail!("the child conversations' ConfigMap has no {LABEL} label: not used");
        }
        let Some(entry) = cm["data"][key(&parent.target)].as_str().filter(|c| !c.is_empty()) else { return Ok(None) };
        match entry.split_once(' ') {
            Some((ctx, bound)) if bound == parent.binding() && !ctx.is_empty() => Ok(Some(ctx.to_string())),
            _ => bail!("a remembered child conversation isn't bound to this parent: not used"),
        }
    }

    /// Remembers `context` as `parent`'s child (or forgets it with `None`), and marks the parent
    /// used now.
    pub async fn set(&self, parent: &Parent, context: Option<&str>) -> anyhow::Result<()> {
        let name = parent.name();
        let used = now().to_string();
        let entry = context.map(|c| format!("{c} {}", parent.binding()));
        let patch = json!({"metadata": {"annotations": {LAST_USED: used}}, "data": {key(&parent.target): entry}});
        let (status, _) = self
            .send(reqwest::Method::PATCH, &self.path(Some(&name)), Some(("application/merge-patch+json", &patch)))
            .await?;
        match status {
            200 => Ok(()),
            404 if context.is_none() => Ok(()),
            404 => {
                let cm = json!({
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "metadata": {
                        "name": name,
                        "namespace": self.namespace,
                        "labels": {LABEL: "true", "app.kubernetes.io/managed-by": "delegate-mcp"},
                        "annotations": {LAST_USED: used},
                    },
                    "data": {key(&parent.target): entry},
                });
                let (status, _) =
                    self.send(reqwest::Method::POST, &self.path(None), Some(("application/json", &cm))).await?;
                // 409: created meanwhile by another call; the next ask writes it again.
                if status >= 300 && status != 409 {
                    bail!("saving the child conversation: HTTP {status}");
                }
                Ok(())
            }
            s => bail!("saving the child conversation: HTTP {s}"),
        }
    }

    /// Removes every parent not used for `ttl`. Returns how many went.
    pub async fn sweep(&self, ttl: Duration) -> anyhow::Result<usize> {
        let url = format!("{}?labelSelector={LABEL}%3Dtrue", self.path(None));
        let (status, list) = self.send(reqwest::Method::GET, &url, None).await?;
        if status != 200 {
            bail!("listing the child conversations: HTTP {status}");
        }
        let cutoff = now().saturating_sub(ttl.as_secs());
        let mut removed = 0;
        for cm in list["items"].as_array().into_iter().flatten() {
            let Some(name) = cm["metadata"]["name"].as_str().filter(|n| n.starts_with("delegate-children-")) else {
                continue;
            };
            if cm["metadata"]["labels"]["app.kubernetes.io/managed-by"] != "delegate-mcp" {
                continue;
            }
            // No readable stamp: treated as old.
            let used =
                cm["metadata"]["annotations"][LAST_USED].as_str().and_then(|u| u.parse::<u64>().ok()).unwrap_or(0);
            if used >= cutoff {
                continue;
            }
            let (status, _) = self.send(reqwest::Method::DELETE, &self.path(Some(name)), None).await?;
            if status < 300 || status == 404 {
                removed += 1;
            }
        }
        Ok(removed)
    }
}
