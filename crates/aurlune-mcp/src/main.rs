//! `aurlune-mcp`: stdio MCP server exposing the daemon's control protocol
//! as tools for Claude sessions (contracts/mcp-tools.md). Every tool is a
//! one-call proxy through `aurlune-core`'s shared control-socket client
//! (`tools.rs`, `AurluneServer::call`); this file only resolves the same
//! control-socket path `aurluned`/`lune` use and wires up the stdio
//! transport.

use aurlune_mcp::tools::AurluneServer;
use rmcp::ServiceExt;
use rmcp::transport::stdio;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout *is* the MCP transport (contracts/mcp-tools.md: "stdio
    // transport"): any log line written there would corrupt the JSON-RPC
    // stream, so logs go to stderr instead.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let socket_path = aurlune_core::config::control_socket_path()
        .map_err(|error| anyhow::anyhow!("resolve control socket path: {error}"))?;

    let service = AurluneServer::new(socket_path).serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
