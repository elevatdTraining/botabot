//! ms-broker's listeners: `:8080` for linking and confirmations (through the `kagent` gateway),
//! `:8081` for the `mail` gateway's ext_authz, `:8082` for the `delegate` gateway's ext_authz,
//! `:8083` for the internal taint API (`delegate-mcp`, `git-broker`), `:8084` for the tools
//! gateway's ext_authz, `:8085` for the embers' tools (MCP, through the tools gateway) and `:8086`
//! for the event broker's wake calls (in-cluster only). Every minute, each ember's mail and chats
//! go to the event broker's ingest ([`ms_broker::ember_source`]). See `README.md` for the
//! environment.
//!
//! `ms-broker ember-check <name> [scope]` starts no listener: it signs in as the ember's agent
//! user, prints `upn=… oid=… scp=… aud=…` from the token's claims (never the token) and exits, 1
//! with Entra's error code if the sign-in fails.

use anyhow::Context;
use connector_core::serve::serve;
use ms_broker::{
    Broker, Config, EntraVerifier, Identity, KubeStore, MemoryStore, Purpose, TokenError, authz_router,
    ember_tools_router, ember_wake_router, init_logging, link_router, taint_router, tools_authz_router,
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

fn identity(issuer: &str) -> Identity {
    Identity::new(
        &env_or("KAGENT_URL", "http://kagent-controller.kagent.svc.cluster.local:8083"),
        &env_or("KAGENT_TOKEN_FILE", "/var/run/secrets/kagent/token"),
        issuer,
    )
}

/// `ember-check <name> [scope]`: the ember's agent-user sign-in, once. No store is touched.
async fn ember_check(args: &[String]) -> anyhow::Result<()> {
    let (Some(name), scope, None) = (args.first(), args.get(1), args.get(2)) else {
        anyhow::bail!("usage: ms-broker ember-check <name> [scope]");
    };
    let config = Config::from_env()?;
    let issuer = required("ENTRA_ISSUER")?;
    let entra = EntraVerifier::new(&issuer, &required("ENTRA_JWKS_URI")?);
    let broker = Broker::new(config, identity(&issuer), entra, MemoryStore::default())?;
    match ms_broker::ember::check(&broker, name, scope.map(String::as_str)).await {
        Ok(line) => {
            println!("{line}");
            Ok(())
        }
        Err(e) => {
            // Only the error code, as the token endpoint gave it: never a token.
            let (kind, code) = match e {
                TokenError::Grant(c) => ("grant", c),
                TokenError::Consent(c) => ("consent", c),
                TokenError::NotSetUp(c) => ("not set up", c),
                TokenError::Refused(c) => ("refused", c),
                TokenError::Unreachable(c) => ("unreachable", c),
            };
            eprintln!("ember-check {name}: {kind}: {code}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("ember-check") {
        return ember_check(&args[1..]).await;
    }
    let config = Config::from_env()?;
    let issuer = required("ENTRA_ISSUER")?;
    let identity = identity(&issuer);
    let entra = EntraVerifier::new(&issuer, &required("ENTRA_JWKS_URI")?);
    let store = KubeStore::in_cluster(&env_or("STORE_NAMESPACE", ""))?;
    let broker = Broker::new(config, identity, entra, store)?;

    // Taints of deleted sessions go (spec D1), and old ember records and shown blocks
    // (retention), checked hourly.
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
                // Mail text isn't kept for ever: shown blocks, settled cards and the like.
                match ms_broker::ember_store::sweep(&broker).await {
                    Ok(n) => log::info!("retention sweep: removed {n}"),
                    Err(e) => log::warn!("retention sweep skipped: {e:#}"),
                }
            }
        });
    }

    // The embers' Graph source: each ember's new mail and chats, every minute.
    if broker.config().embers.iter().next().is_some() {
        let broker = broker.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ms_broker::ember_source::POLL_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                ms_broker::ember_source::poll_all(&broker).await;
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
    let (a, b, c, d, e, f, g) = tokio::join!(
        run("ms-broker link", "LINK_ADDR", "0.0.0.0:8080", link_router(broker.clone())),
        run("ms-broker mail ext_authz", "AUTHZ_ADDR", "0.0.0.0:8081", authz_router(broker.clone(), Purpose::Mail)),
        run(
            "ms-broker delegate ext_authz",
            "DELEGATE_AUTHZ_ADDR",
            "0.0.0.0:8082",
            authz_router(broker.clone(), Purpose::Delegate)
        ),
        run("ms-broker taint", "TAINT_ADDR", "0.0.0.0:8083", taint_router(broker.clone())),
        run("ms-broker tools ext_authz", "TOOLS_AUTHZ_ADDR", "0.0.0.0:8084", tools_authz_router(broker.clone())),
        run(
            "ms-broker ember tools",
            "EMBER_TOOLS_ADDR",
            "0.0.0.0:8085",
            ember_tools_router(broker.clone(), shutdown.clone())
        ),
        run("ms-broker ember wake", "EMBER_WAKE_ADDR", "0.0.0.0:8086", ember_wake_router(broker)),
    );
    a.and(b).and(c).and(d).and(e).and(f).and(g)
}
