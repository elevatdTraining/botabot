//! namer: names conversations with Haiku ([`meter::namer`]). One listener, `LISTEN_ADDR`
//! (default `0.0.0.0:8080`): `POST /namer`, reached only through the Entra-checked `kagent`
//! gateway, and `/healthz`.
//!
//! Environment:
//! - `KAGENT_URL` (required): the `kagent` gateway, for the owner check.
//! - `NAMER_LLM_URL` (required): the namer-only Messages endpoint on the `llm` gateway (full URL).
//! - `NAMER_SA_TOKEN_FILE` (default `/var/run/secrets/llm-namer/token`): namer's projected
//!   ServiceAccount token (audience `llm-namer`), read on every call.
//! - `NAMER_MODEL` (default `claude-haiku-5-5`).
//! - `METER_URL` (required): meter's internal port, e.g. `http://meter.meter:9102`.
//! - `METER_NAMING_TOKEN` (required, from a Secret): the bearer for meter's `/internal/naming`.
//! - `RUST_LOG`.
//!
//! namer holds no model API key: the gateway authenticates it by its ServiceAccount token.

use anyhow::Context;
use connector_core::secret::Secret;
use connector_core::serve::{init_logging, serve};
use meter::namer::{Config, Namer, router};
use meter::owner::Kagent;
use tokio_util::sync::CancellationToken;

fn env_or(k: &str, default: &str) -> String {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
}

fn required(k: &str) -> anyhow::Result<String> {
    let v = env_or(k, "");
    anyhow::ensure!(!v.is_empty(), "{k} is not set");
    Ok(v)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let kagent = Kagent::new(&required("KAGENT_URL")?)?;
    let model = env_or("NAMER_MODEL", "claude-haiku-5-5");
    anyhow::ensure!(meter::is_model_name(&model), "NAMER_MODEL is not a model name");
    let cfg = Config {
        llm_url: required("NAMER_LLM_URL")?,
        token_file: env_or("NAMER_SA_TOKEN_FILE", "/var/run/secrets/llm-namer/token").into(),
        model,
        meter_url: required("METER_URL")?,
        naming_token: Secret::from_env("METER_NAMING_TOKEN").context("the meter naming token")?,
    };
    log::info!("namer: model={}", cfg.model);
    let namer = Namer::new(kagent, cfg)?;
    serve("namer", &env_or("LISTEN_ADDR", "0.0.0.0:8080"), router(namer), CancellationToken::new()).await
}
