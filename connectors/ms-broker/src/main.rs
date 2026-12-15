//! ms-broker's listeners: `:8080` for linking and confirmations (through the `kagent` gateway),
//! `:8081` for the `mail` gateway's ext_authz, `:8082` for the `delegate` gateway's ext_authz,
//! `:8083` for the internal taint API (`delegate-mcp`, `git-broker`) and `:8084` for the tools
//! gateway's ext_authz. See `README.md` for the environment.

use anyhow::Context;
use connector_core::serve::{init_logging, serve};
use ms_broker::{
    Broker, Config, EntraVerifier, Identity, KubeStore, Purpose, authz_router, link_router, taint_router,
    tools_authz_router,
};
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

    // Taints of deleted sessions go (spec D1), checked hourly.
    {
        let broker = broker.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ms_broker::taint::SWEEP_EVERY);
            loop {
                every.tick().await;
                match ms_broker::taint::sweep(&broker, ms_broker::taint::SWEEP_GRACE).await {
                    Ok(n) => log::info!("taint sweep: removed {n}"),
                    Err(e) => log::warn!("taint sweep skipped: {e:#}"),
                }
            }
        });
    }

    let shutdown = CancellationToken::new();
    // Any listener ending (a signal, or a failure) ends them all.
    let run = |name: &'static str, addr_var: &str, default: &str, router| {
        let (shutdown, addr) = (shutdown.clone(), env_or(addr_var, default));
        async move {
            let r = serve(name, &addr, router, shutdown.clone()).await;
            shutdown.cancel();
            r
        }
    };
    let (a, b, c, d, e) = tokio::join!(
        run("ms-broker link", "LINK_ADDR", "0.0.0.0:8080", link_router(broker.clone())),
        run("ms-broker mail ext_authz", "AUTHZ_ADDR", "0.0.0.0:8081", authz_router(broker.clone(), Purpose::Mail)),
        run(
            "ms-broker delegate ext_authz",
            "DELEGATE_AUTHZ_ADDR",
            "0.0.0.0:8082",
            authz_router(broker.clone(), Purpose::Delegate)
        ),
        run("ms-broker taint", "TAINT_ADDR", "0.0.0.0:8083", taint_router(broker.clone())),
        run("ms-broker tools ext_authz", "TOOLS_AUTHZ_ADDR", "0.0.0.0:8084", tools_authz_router(broker)),
    );
    a.and(b).and(c).and(d).and(e)
}
