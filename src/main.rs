mod bytevirt;
mod config;
mod cycle;
mod mihomo;
mod server;
mod traffic;
mod xray_grpc;

use crate::config::AppConfig;
use crate::server::{build_router, AppState};
use crate::traffic::TrafficManager;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config_dir = parse_config_dir()?;
    info!("Loading LiteSub config from {}", config_dir.display());

    let config = Arc::new(AppConfig::load_from_dir(&config_dir)?);
    let template_path = config.template_file_path(&config_dir);
    if !template_path.exists() {
        bail!(
            "Mihomo template file not found: {}",
            template_path.display()
        );
    }

    let traffic = Arc::new(TrafficManager::load_or_init(config.clone(), &config_dir)?);

    // Initial poll on startup so fresh data is available immediately.
    traffic.poll_once().await;

    // Background polling & monthly reset loop.
    let poller_traffic = traffic.clone();
    let poll_interval = Duration::from_secs(config.xray.poll_interval_secs);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    let poller_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick since we already polled above.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    poller_traffic.poll_once().await;
                }
                _ = shutdown_rx.changed() => {
                    info!("Traffic poller shutting down");
                    break;
                }
            }
        }
    });

    let users_by_token = Arc::new(
        config
            .users
            .iter()
            .cloned()
            .map(|u| (u.token.clone(), u))
            .collect::<HashMap<_, _>>(),
    );

    let app_state = AppState {
        config: config.clone(),
        template_path,
        traffic: traffic.clone(),
        users_by_token,
    };
    let router = build_router(app_state);

    let listener = TcpListener::bind(&config.server.listen)
        .await
        .with_context(|| format!("failed to bind HTTP server on {}", config.server.listen))?;
    info!(
        "LiteSub listening on http://{}{}/<token> ({} users, billing={:?}, bytevirt={})",
        config.server.listen,
        config.normalized_sub_path(),
        config.users.len(),
        config.traffic.billing_mode,
        config.vps.bytevirt
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server error")?;

    let _ = shutdown_tx.send(true);
    let _ = poller_handle.await;

    if let Err(err) = traffic.persist_now().await {
        warn!("Failed to persist traffic state on shutdown: {err:#}");
    }
    info!("LiteSub exited cleanly");
    Ok(())
}

fn parse_config_dir() -> Result<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config-dir" => {
                let dir = args
                    .next()
                    .context("missing value for --config-dir")?;
                return Ok(PathBuf::from(dir));
            }
            "-h" | "--help" => {
                println!(
                    "LiteSub - Lightweight Mihomo subscription & Xray traffic stats service\n\n\
                     USAGE:\n    litesub [--config-dir <DIR>]\n\n\
                     OPTIONS:\n    -c, --config-dir <DIR>    Configuration directory (env: LITESUB_CONFIG_DIR, default: ./config)\n    -h, --help                Print help"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    if let Ok(env_dir) = std::env::var("LITESUB_CONFIG_DIR") {
        if !env_dir.trim().is_empty() {
            return Ok(PathBuf::from(env_dir));
        }
    }
    Ok(PathBuf::from("./config"))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received");
}
