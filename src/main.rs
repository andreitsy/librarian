mod annotations;
mod calibre;
mod config;
mod converter;
mod covers;
mod djvu_outline;
mod markdown;
mod metadata;
mod routes;
mod state;
mod temp_files;
#[cfg(test)]
mod test_support;
mod time_util;

use std::io::IsTerminal;
use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::annotations::AnnotatedPdfs;
use crate::calibre::CatalogStore;
use crate::config::{CliAction, Config};
use crate::converter::PdfConverter;
use crate::routes::{build_router, AppState};
use crate::state::StateStore;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = match Config::load()? {
        CliAction::Run(cfg) => cfg,
        CliAction::Help(text) => {
            println!("{text}");
            return Ok(());
        }
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("librarian=info,tower_http=info")),
        )
        // Color codes would end up in log files, too.
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    std::fs::create_dir_all(&config.pdf_cache_dir)?;
    std::fs::create_dir_all(&config.cover_cache_dir)?;

    let state_store = StateStore::open(&config.state_db)?;
    let catalog = CatalogStore::new(
        config.metadata_db.clone(),
        state_store.clone(),
        config.catalog_refresh_secs,
    );
    let converter = PdfConverter::new(config.clone(), state_store.clone());
    let annotations =
        AnnotatedPdfs::new(&config.data_dir, &config.calibre_dir, state_store.clone());
    annotations.migrate_unrecorded(&catalog.snapshot());

    let bind_addr = config.bind_addr;
    info!(
        %bind_addr,
        base_path = %if config.base_path.is_empty() { "/" } else { &config.base_path },
        calibre_dir = %config.calibre_dir.display(),
        metadata_db = %config.metadata_db.display(),
        data_dir = %config.data_dir.display(),
        state_db = %config.state_db.display(),
        pdf_cache_dir = %config.pdf_cache_dir.display(),
        cover_cache_dir = %config.cover_cache_dir.display(),
        static_dir = %config.static_dir.display(),
        pdfjs_dir = %config.pdfjs_dir.display(),
        ddjvu = %config.ddjvu_bin.display(),
        ddjvu_quality = config.ddjvu_quality,
        djvused = %config.djvused_bin.display(),
        gs = %config.gs_bin.display(),
        mutool = %config.mutool_bin.display(),
        ps2pdf = %config.ps2pdf_bin.display(),
        "starting librarian server"
    );

    let app_state = Arc::new(AppState {
        config,
        catalog,
        state: state_store,
        converter,
        annotations,
    });

    let app = build_router(app_state);
    let listener = TcpListener::bind(bind_addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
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
    info!("shutdown signal received");
}
