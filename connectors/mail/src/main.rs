//! mail-mcp: read-only tools over the signed-in person's own Outlook mail, through Microsoft
//! Graph, over MCP StreamableHTTP at `0.0.0.0:8080/mcp`. It holds no credential: each call
//! carries the caller's Graph token (`Authorization: Bearer`, from the `mail` gateway's OBO
//! exchange), which is sent to Graph for that call only and never logged. Four tools are offered;
//! the gateway allows three (`list_folders` is withheld there, to prove the allow-list).

mod mcp;

use connector_core::Upstream;
use mail_mcp::Mail;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    connector_core::serve::init_logging();
    let upstream = Upstream::from_env("mail-mcp", "GRAPH_BASE_URL", "https://graph.microsoft.com")?
        .with_version(env!("CARGO_PKG_VERSION"));
    let shutdown = CancellationToken::new();
    let app = connector_core::mcp::router(mcp::MailServer::new(Mail::new(upstream)), shutdown.clone());
    connector_core::serve("mail-mcp", "0.0.0.0:8080", app, shutdown).await
}
