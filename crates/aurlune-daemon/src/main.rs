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
use aurluned::mpv::Mpv;
use aurluned::notify::DesktopNotifier;
use aurluned::player::Player;
use aurluned::scheduler::Scheduler;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let socket_path = config::control_socket_path()?;
    let lock_path = config::daemon_lock_path()?;
    let db_path = config::database_path()?;
    let covers_dir = config::covers_dir()?;
    let mpv_socket_path = config::mpv_socket_path()?;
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

    // T025: the real player -- a supervised `mpv` session (research.md R2)
    // and the desktop notifier (T027), gated on `settings.notifications`
    // (data-model.md). `spawn_event_loop` starts the eof-driven
    // auto-advance task (T024); `serve` below drives the rest through
    // `control.rs`'s dispatch.
    let mpv = Mpv::spawn(mpv_socket_path);
    let notifications_enabled = settings::get_notifications(&pool).await?;
    let notifier = Box::new(DesktopNotifier::new(notifications_enabled));
    let player = Player::start(pool.clone(), mpv, notifier).await?;
    player.spawn_event_loop();

    // T042: nightly sync, re-armed after every run against the system
    // clock -- `scheduler.rs`'s own doc has the full FR-003 rationale.
    Scheduler::new(pool.clone(), Arc::clone(&sync_runner)).spawn();

    aurluned::serve(DaemonConfig {
        socket_path,
        lock_path,
        pool,
        sync_runner,
        player,
    })
    .await?;

    Ok(())
}
