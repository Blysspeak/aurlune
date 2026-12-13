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
use aurluned::mpris::DbusDesktop;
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
        covers_dir.clone(),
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
    player.set_covers_dir(covers_dir);
    player.set_remote(Arc::clone(&sync_runner));
    player.spawn_event_loop();
    // mpv starts at its own default volume, not the persisted one.
    if let Err(error) = player.apply_volume().await {
        tracing::warn!(%error, "could not hand mpv the persisted volume");
    }

    // FIX-MPRIS: registers org.mpris.MediaPlayer2.aurlune on the session
    // bus, sharing this same `player` (an `Arc` clone, via `Arc<Player>`'s
    // `PlayerControl` impl in player.rs) as the interface mpris-server
    // calls back into -- inbound mpris calls and this daemon's own
    // PropertiesChanged/Seeked pushes (player.rs) both then reach the one
    // live player. A missing or unreachable session bus (headless run,
    // most CI/test environments) degrades to the `NoopDesktop` `player`
    // already holds from `Player::start`, rather than aborting the daemon
    // -- MPRIS is a convenience, never the control socket (mpris.rs's own
    // `DbusDesktop::connect` doc).
    match DbusDesktop::connect(Arc::clone(&player)).await {
        Ok(desktop) => player.set_desktop(Box::new(desktop)).await,
        Err(error) => {
            tracing::warn!(
                %error,
                "failed to register org.mpris.MediaPlayer2.aurlune on the session bus; MPRIS pushes disabled"
            );
        }
    }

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
