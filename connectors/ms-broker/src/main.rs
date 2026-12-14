//! ms-broker's two listeners: `:8080` for linking (through the `kagent` gateway) and `:8081` for
//! the `mail` gateway's ext_authz. See `README.md` for the environment.

use anyhow::Context;
use connector_core::serve::{init_logging, serve};
use ms_broker::{Broker, Config, EntraVerifier, Identity, KubeStore, authz_router, link_router};
use tokio_util::sync::CancellationToken;

fn env_or(k: &str, default: &str) -> String {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
}

fn required(k: &str) -> anyhow::Result<String> {
    let v = std::env::var(k).with_context(|| format!("{k} is not set"))?;
    let v = v.trim().to_string();
    anyhow::ensure!(!v.is_empty(), "{k} is blank");
    Ok(v)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let config = Config::from_env()?;
    let issuer = required("ENTRA_ISSUER")?;
    let identity = Identity::new(
        &env_or("KAGENT_URL", "http://kagent-controller.kagent.svc.cluster.local:8083"),
        &env_or("KAGENT_TOKEN_FILE", "/var/run/secrets/kagent/token"),
        &issuer,
    );
    let entra = EntraVerifier::new(&issuer, &required("ENTRA_JWKS_URI")?);
    let store = KubeStore::in_cluster(&env_or("STORE_NAMESPACE", ""))?;
    let broker = Broker::new(config, identity, entra, store)?;

    let shutdown = CancellationToken::new();
    let (link_addr, authz_addr) = (env_or("LINK_ADDR", "0.0.0.0:8080"), env_or("AUTHZ_ADDR", "0.0.0.0:8081"));
    let link = serve("ms-broker link", &link_addr, link_router(broker.clone()), shutdown.clone());
    let authz = serve("ms-broker ext_authz", &authz_addr, authz_router(broker), shutdown.clone());
    // Either listener ending (a signal, or a failure) ends both.
    let (a, b) = tokio::join!(
        async {
            let r = link.await;
            shutdown.cancel();
            r
        },
        async {
            let r = authz.await;
            shutdown.cancel();
            r
        }
    );
    a.and(b)
}
