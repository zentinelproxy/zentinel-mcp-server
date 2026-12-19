use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use zentinel_mcp_server::config::Config;
use zentinel_mcp_server::protocol::Server;
use zentinel_mcp_server::server::router;

/// An MCP server for systems that do not speak MCP, built to run behind a
/// Zentinel MCP route.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The configuration file.
    #[arg(short, long, default_value = "zentinel-mcp-server.kdl", global = true)]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Check the configuration, its secrets and its queries, and exit.
    Check,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let config = Config::load(&cli.config)?;
    let server = Arc::new(Server::new(&config)?);
    server.verify().await?;
    if let Some(Command::Check) = cli.command {
        println!(
            "{}: {} tools from {} sources",
            cli.config.display(),
            config.tools.len(),
            config.sources.len()
        );
        return Ok(());
    }

    let app = router(server, &config.server.path, config.server.max_request_bytes);
    let listener = tokio::net::TcpListener::bind(config.server.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.server.listen))?;
    tracing::info!(
        address = %listener.local_addr()?,
        path = %config.server.path,
        tools = config.tools.len(),
        "listening"
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing the SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
    tracing::info!("shutting down");
}
