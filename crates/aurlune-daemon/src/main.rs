//! `aurluned`: thin process entry point. All real startup wiring (paths,
//! token, catalogue pool, `SyncRunner`) happens here so the library crate
//! (`lib.rs`/`control.rs`) stays free of environment/process concerns and
//! testable in-process (`tests/control_flow.rs`).

use std::sync::Arc;

use aurlune_core::catalogue::{db, settings};
use aurlune_core::config;
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let socket_path = config::control_socket_path()?;
    let lock_path = config::daemon_lock_path()?;
    let db_path = config::database_path()?;
    let covers_dir = config::covers_dir()?;
    let token = config::read_token()?;

    let pool = db::open(&db_path).await?;
    let collection_root = settings::get_collection_root(&pool).await?;

    let yandex = YandexClient::new(&token)?;
    let sync_runner = Arc::new(SyncRunner::new(
        pool.clone(),
        yandex,
        token,
        collection_root,
        covers_dir,
    )?);

    aurluned::serve(DaemonConfig {
        socket_path,
        lock_path,
        pool,
        sync_runner,
    })
    .await?;

    Ok(())
}
