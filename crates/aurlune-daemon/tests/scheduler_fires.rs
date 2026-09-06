//! Proof for T042: [`Scheduler`] actually fires -- not just that
//! [`next_run_at`] computes the right instant (that is
//! `src/scheduler.rs`'s own unit-test job), but that a real
//! `Scheduler::with_clock(...).spawn()` sleeps for the duration it
//! computed and then calls `SyncRunner::run(Trigger::Nightly)`.
//!
//! `sync_hour_local` cannot literally be set to "now plus 2 seconds" (it
//! is an hour-of-day setting, `data-model.md`'s `sync_hour_local (4)`
//! `0..=23` column), so this test's [`FixedClock`] reports a fixed,
//! hardcoded "now" that sits exactly two seconds before the configured
//! hour -- `Scheduler::run_one_cycle` never re-reads the clock while
//! asleep, so a `Clock` frozen at a single instant is all a real
//! `tokio::time::sleep` needs to fire on a real, short wall-clock delay.
//! This never touches the real network: `sync_runner` points at a bare
//! local `wiremock` server, the same pattern `tests/control_flow.rs`
//! uses.

use std::sync::Arc;
use std::time::Duration;

use aurlune_core::catalogue::{db, settings};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::scheduler::{Clock, Scheduler};
use chrono::{DateTime, Local, TimeZone};
use sqlx::{Row, SqlitePool};
use wiremock::MockServer;

/// Reports a fixed instant, two seconds before `sync_hour_local` below --
/// see this file's own doc for why an hour-granularity setting still
/// lets the test fire in ~2 real seconds.
struct FixedClock(DateTime<Local>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Local> {
        self.0
    }
}

/// The hour this test pins `settings.sync_hour_local` to; `FixedClock`
/// reports "now" as two seconds before this same hour, same (arbitrary,
/// DST-free at this date) calendar day.
const TARGET_HOUR: u32 = 4;

/// Polls `sync_runs` until at least one `nightly`-triggered row exists,
/// or panics past a generous deadline -- the scheduler's own sleep is
/// exactly 2s, so 10s of slack comfortably covers scheduling jitter
/// without the test hanging on a genuine failure to fire.
async fn wait_for_nightly_run(pool: &SqlitePool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let count: i64 =
            sqlx::query("SELECT COUNT(*) FROM sync_runs WHERE \"trigger\" = 'nightly'")
                .fetch_one(pool)
                .await
                .expect("query sync_runs")
                .get(0);
        if count > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "scheduler never ran a nightly sync within the deadline"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn scheduler_fires_a_nightly_sync_close_to_the_configured_hour() {
    let db_dir = tempfile::tempdir().expect("temp db dir");
    let pool = db::open(db_dir.path().join("aurlune.db"))
        .await
        .expect("open temp catalogue db");

    settings::set_sync_hour_local(&pool, TARGET_HOUR as u8)
        .await
        .expect("pin sync_hour_local");

    let collection_dir = tempfile::tempdir().expect("temp collection dir");
    settings::set_collection_root(&pool, collection_dir.path())
        .await
        .expect("pin collection_root");
    let covers_dir = tempfile::tempdir().expect("temp covers dir");

    // A bare local server standing in for the Yandex Music API: nothing
    // mounted, so `/account/status` 404s (wiremock's own default) and
    // `SyncRunner::run` records a `failed` outcome -- this test only
    // cares that a `sync_runs` row was written at all, proving the
    // scheduler actually called `run`, not what that run's outcome was.
    let yandex_server = MockServer::start().await;
    let yandex = YandexClient::with_base_url("test-token", yandex_server.uri())
        .expect("build YandexClient against the local mock server");
    let sync_runner = Arc::new(
        SyncRunner::new(
            pool.clone(),
            yandex,
            "test-token".to_string(),
            collection_dir.path().to_path_buf(),
            covers_dir.path().to_path_buf(),
        )
        .expect("build SyncRunner"),
    );

    let now = Local
        .with_ymd_and_hms(2024, 1, 1, TARGET_HOUR - 1, 59, 58)
        .earliest()
        .expect("valid local instant two seconds before the target hour");
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));

    let scheduler = Scheduler::with_clock(pool.clone(), sync_runner, clock);
    let handle = scheduler.spawn();

    wait_for_nightly_run(&pool).await;

    handle.abort();
}
