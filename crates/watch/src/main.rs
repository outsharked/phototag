// crates/watch/src/main.rs
use std::path::PathBuf;

use clap::Parser;
use std::sync::Arc;

use phototag_watch::{
    backfill, client::TaggerClient, config, exif::ExifTool, index::Index, service, watcher,
};

/// Tags images in the configured photo library roots: as a long-running
/// service with a web UI (--serve), by watching for new files (the default),
/// or with one walk of the roots (--backfill).
#[derive(Debug, Parser)]
#[command(name = "phototag-watch")]
struct Cli {
    /// Path to the phototag-watch TOML config file.
    #[arg(long, default_value = "phototag-watch.toml")]
    config: PathBuf,

    /// Run the service: scan the roots on a schedule, tag queued files, and
    /// serve the web UI (see the [service] config section).
    #[arg(long, conflicts_with = "backfill")]
    serve: bool,

    /// With --serve, start with the worker paused.
    #[arg(long)]
    paused: bool,

    /// Walk the configured roots once instead of watching.
    #[arg(long)]
    backfill: bool,

    /// With --backfill, only process the root with this name.
    #[arg(long)]
    backfill_root: Option<String>,

    /// With --backfill, also re-tag files whose phototag marker is older
    /// than this build's version (adding fresh keywords, never removing
    /// existing ones). Has no effect without --backfill.
    #[arg(long)]
    reindex_outdated: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let config = config::load_config(&cli.config)?;
    let client = TaggerClient::new(config.server_url.clone());

    if cli.serve {
        let index = Arc::new(Index::open(&config.service.index_path)?);
        let settings = service::RuntimeSettings {
            roots: config.roots.clone(),
            watch: config.watch.clone(),
            scan_interval: config.service.scan_interval(),
            max_attempts: config.service.max_attempts,
            server_url: config.server_url.clone(),
            quiet_hours: config.service.quiet_hours.clone(),
            faces: config.faces.clone(),
        };
        let svc = service::Service::new(index, ExifTool::new(), settings, cli.paused);
        if let Some(feed_cfg) = config.service.changes.clone() {
            let feed = phototag_watch::feed::Feed::new(svc.clone(), feed_cfg)?;
            svc.update_feed_status(|_| {});
            tokio::spawn(feed.run());
        }
        tokio::spawn(svc.clone().run_scheduler());
        tokio::spawn(svc.clone().run_worker());
        if config.faces.enabled {
            tokio::spawn(svc.clone().run_face_worker());
        }
        let app = phototag_watch::web::router(phototag_watch::web::WebState::new(
            svc,
            config.service.cache_dir.clone(),
        ));
        let listener = tokio::net::TcpListener::bind(&config.service.listen_addr).await?;
        tracing::info!(addr = %config.service.listen_addr, "phototag-watch UI listening");
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await?;
        return Ok(());
    }

    if cli.backfill {
        backfill::run_backfill(
            &config,
            &client,
            cli.backfill_root.as_deref(),
            cli.reindex_outdated,
        )
        .await?;
    } else {
        watcher::run_watch(config, client).await?;
    }
    Ok(())
}
