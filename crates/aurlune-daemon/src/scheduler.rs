//! T042: the nightly sync scheduler (research.md R9, spec FR-003 --
//! "System MUST run the sync once per day at a configurable night-time
//! hour and on explicit command; a failed or skipped run MUST be logged
//! and retried on the next occasion").
//!
//! [`Scheduler`] owns a loop, not a timer callback: it reads
//! `settings.sync_hour_local` fresh on every iteration (so a change to
//! the setting takes effect on the very next re-arm without a daemon
//! restart), asks its [`Clock`] for "now", computes the next local
//! occurrence of that hour via [`next_run_at`], sleeps exactly that long
//! with `tokio::time::sleep` (a real timer -- the clock is only
//! consulted to pick the *duration*, never polled again while asleep),
//! then runs one sync pass with [`Trigger::Nightly`] and logs the
//! outcome. Looping back around after every run is the "re-arm" this
//! task asks for: nothing here holds state across iterations besides
//! `self`.
//!
//! `SyncRunner::run` (see its module doc) already turns "no network" into
//! [`SyncOutcome::SkippedOffline`] instead of an `Err` -- this scheduler's
//! own job for FR-003's "logged" half is just to notice that outcome and
//! `tracing::warn!` it; the runner never bubbles a network error up here
//! for the scheduler to catch.
//!
//! [`next_run_at`] is generic over `Tz: TimeZone` on purpose, not tied to
//! `chrono::Local`: production only ever calls it with `Tz = Local`
//! (`SystemClock`), but that genericity is what lets this file's own
//! unit tests feed it real `chrono_tz` zones (`Europe::Berlin`, which
//! actually springs forward/falls back) to prove the day-boundary and
//! DST arithmetic without touching the process' system timezone --
//! mutating `TZ` at runtime is both `unsafe` (edition 2024 marks
//! `env::set_var` an `unsafe fn`) and racy against whichever other test
//! in this binary calls `chrono::Local::now()` at the same time.
//! `chrono-tz` is a new dev-only dependency this task adds for exactly
//! that reason (not a runtime dependency -- see this crate's
//! `Cargo.toml`).

use std::sync::Arc;
use std::time::Duration as StdDuration;

use aurlune_core::catalogue::settings;
use aurlune_core::sync::runner::{SyncOutcome, SyncRunner, Trigger};
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDateTime, TimeZone};
use sqlx::SqlitePool;

/// How long to wait before retrying after a bug that stops the scheduler
/// from computing or reading its own next run at all (a corrupt
/// `sync_hour_local` row, or [`next_run_at`] exhausting its own bounded
/// search) -- both are unreachable in practice
/// (`settings::set_sync_hour_local` rejects anything outside `0..=23`,
/// and [`next_run_at`]/[`resolve_earliest`] only ever fail past a week/6h
/// of scanning), but "unreachable" is not "impossible", and this must
/// never busy-loop or panic on either.
const FALLBACK_RETRY: StdDuration = StdDuration::from_secs(3600);

/// Injectable source of "now" (FR-003's own words, "a configurable
/// night-time hour", need something to compare against). Production
/// (`main.rs`) uses [`SystemClock`]; `tests/scheduler_fires.rs` feeds a
/// clock frozen a couple of seconds before the configured
/// `sync_hour_local`, so the whole re-arm loop can be observed firing in
/// real (short) wall-clock time without waiting for an actual local hour
/// to arrive.
pub trait Clock: Send + Sync {
    /// The current local time, in whatever timezone this process is
    /// configured for (matches [`chrono::Local`]'s own contract).
    fn now(&self) -> DateTime<Local>;
}

/// The real clock: the system's configured local timezone, same as every
/// other `chrono::Local::now()` call in this codebase.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Local> {
        Local::now()
    }
}

/// Owns the nightly-sync loop. Built once in `main.rs` and handed off to
/// its own task via [`Scheduler::spawn`]; nothing else holds a reference
/// to it afterwards, the same shape `Player::spawn_event_loop` already
/// uses for the mpv auto-advance task.
pub struct Scheduler {
    pool: SqlitePool,
    sync_runner: Arc<SyncRunner>,
    clock: Arc<dyn Clock>,
}

impl Scheduler {
    /// Production constructor: the real [`SystemClock`].
    pub fn new(pool: SqlitePool, sync_runner: Arc<SyncRunner>) -> Self {
        Self::with_clock(pool, sync_runner, Arc::new(SystemClock))
    }

    /// Same, with an injected [`Clock`] -- the hook `tests/scheduler_fires.rs`
    /// uses to make "the configured hour" arrive in a couple of real
    /// seconds instead of waiting for an actual local hour boundary.
    pub fn with_clock(
        pool: SqlitePool,
        sync_runner: Arc<SyncRunner>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Scheduler {
            pool,
            sync_runner,
            clock,
        }
    }

    /// Spawns the loop on its own task and returns immediately. The
    /// returned handle is deliberately droppable: production (`main.rs`)
    /// never joins it (the daemon's own lifetime *is* the scheduler's),
    /// and a dropped `JoinHandle` detaches rather than aborts the task
    /// (same as `player.spawn_event_loop()`'s already-established
    /// pattern in `main.rs`).
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move { self.run_forever().await })
    }

    async fn run_forever(self) {
        loop {
            self.run_one_cycle().await;
        }
    }

    /// One arm-sleep-run-log cycle. Split out of [`Self::run_forever`]
    /// only so every failure path reads as "handle this, then let the
    /// loop compute the next arm time again" rather than a nested
    /// `match` inside an infinite loop.
    async fn run_one_cycle(&self) {
        let hour = match settings::get_sync_hour_local(&self.pool).await {
            Ok(hour) => hour,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "scheduler: reading settings.sync_hour_local failed, retrying in an hour"
                );
                tokio::time::sleep(FALLBACK_RETRY).await;
                return;
            }
        };

        let now = self.clock.now();
        let Some(next) = next_run_at(now, hour) else {
            tracing::error!(
                sync_hour_local = hour,
                "scheduler: could not compute the next nightly-sync run, retrying in an hour"
            );
            tokio::time::sleep(FALLBACK_RETRY).await;
            return;
        };

        let sleep_for = (next - now).to_std().unwrap_or(StdDuration::ZERO);
        tokio::time::sleep(sleep_for).await;

        match self.sync_runner.run(Trigger::Nightly).await {
            Ok(run) if run.outcome == SyncOutcome::SkippedOffline => {
                // FR-003: "a failed or skipped run MUST be logged and
                // retried on the next occasion" -- the retry itself is
                // just this loop's next iteration re-arming for
                // tomorrow's same hour; this is the "logged" half.
                tracing::warn!(
                    run_id = run.id,
                    "scheduler: nightly sync skipped -- offline (FR-003)"
                );
            }
            Ok(run) => {
                tracing::info!(
                    run_id = run.id,
                    outcome = ?run.outcome,
                    new_count = run.new_count,
                    failed_count = run.failed_count,
                    "scheduler: nightly sync finished"
                );
            }
            Err(error) => {
                tracing::error!(%error, "scheduler: nightly sync run failed to record a sync_runs row");
            }
        }
    }
}

/// The next moment, strictly after `now`, that reads as `sync_hour_local:00:00`
/// in `now`'s own timezone -- today if that has not passed yet, otherwise
/// the earliest later day it resolves on (see [`resolve_earliest`] for
/// what "resolves" means across a DST gap/fold). Bounded to eight days of
/// scanning so a genuine bug (or an exhausted [`resolve_earliest`] every
/// single day, which would itself mean tzdata is broken) returns `None`
/// instead of looping forever -- `Scheduler::run_one_cycle` treats `None`
/// as a bug to log and retry later, never a reason to panic.
fn next_run_at<Tz: TimeZone>(now: DateTime<Tz>, sync_hour_local: u8) -> Option<DateTime<Tz>> {
    const MAX_DAYS_SCANNED: u32 = 8;

    let tz = now.timezone();
    let mut date = now.date_naive();
    for _ in 0..MAX_DAYS_SCANNED {
        let naive = date.and_hms_opt(u32::from(sync_hour_local), 0, 0)?;
        if let Some(candidate) = resolve_earliest(&tz, naive)
            && candidate > now
        {
            return Some(candidate);
        }
        date = date.succ_opt()?;
    }
    None
}

/// Resolves one naive local wall-clock instant against `tz`, handling the
/// two ways a civil time can fail to name a unique instant across a DST
/// transition: a spring-forward *gap* (that wall-clock minute never
/// happens -- `LocalResult::None`) or a fall-back *fold* (it happens
/// twice -- `LocalResult::Ambiguous`). A fold picks the earlier of the
/// two instants (fires the sync as soon as the hour is reachable at all,
/// rather than waiting for its second occurrence); a gap steps forward a
/// minute at a time -- bounded to six hours, comfortably past every real
/// DST shift on record -- until wall-clock time exists again, landing
/// exactly on the first valid instant past the gap (this file's own DST
/// unit tests below assert that against `Europe::Berlin`'s real 2024
/// transitions, not a synthetic one).
fn resolve_earliest<Tz: TimeZone>(tz: &Tz, mut naive: NaiveDateTime) -> Option<DateTime<Tz>> {
    const MAX_GAP_MINUTES: u32 = 6 * 60;

    for _ in 0..=MAX_GAP_MINUTES {
        if let Some(resolved) = naive.and_local_timezone(tz.clone()).earliest() {
            return Some(resolved);
        }
        naive = naive.checked_add_signed(ChronoDuration::minutes(1))?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeDelta, Utc};
    use chrono_tz::Europe::Berlin;

    /// `now` is mid-afternoon, `sync_hour_local` is later today -- the
    /// next run is today at that hour, same calendar date.
    #[test]
    fn same_day_when_the_hour_has_not_passed_yet() {
        let now = Utc
            .with_ymd_and_hms(2026, 6, 15, 14, 0, 0)
            .earliest()
            .expect("valid instant");
        let next = next_run_at(now, 22).expect("computable");
        assert_eq!(
            next,
            Utc.with_ymd_and_hms(2026, 6, 15, 22, 0, 0)
                .earliest()
                .expect("valid instant")
        );
    }

    /// `now` is already past today's `sync_hour_local` -- the next run
    /// crosses the day boundary to tomorrow's same hour (this task's
    /// named "across a day boundary" case).
    #[test]
    fn rolls_over_to_tomorrow_once_todays_hour_has_passed() {
        let now = Utc
            .with_ymd_and_hms(2026, 6, 15, 23, 30, 0)
            .earliest()
            .expect("valid instant");
        let next = next_run_at(now, 4).expect("computable");
        assert_eq!(
            next,
            Utc.with_ymd_and_hms(2026, 6, 16, 4, 0, 0)
                .earliest()
                .expect("valid instant")
        );
    }

    /// A day boundary that is also a year boundary -- `succ_opt` carries
    /// the rollover correctly rather than stopping at `None`.
    #[test]
    fn rolls_over_across_a_year_boundary() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 31, 23, 0, 0)
            .earliest()
            .expect("valid instant");
        let next = next_run_at(now, 4).expect("computable");
        assert_eq!(
            next,
            Utc.with_ymd_and_hms(2027, 1, 1, 4, 0, 0)
                .earliest()
                .expect("valid instant")
        );
    }

    /// Real `Europe/Berlin` spring-forward, confirmed against this
    /// machine's own tzdata (`zdump -v Europe/Berlin`): local clocks
    /// jump from 02:00 CET straight to 03:00 CEST on 2024-03-31, so
    /// 02:00 never happens that day. `sync_hour_local = 2` must resolve
    /// to the first instant past the gap, 03:00 CEST (= 01:00 UTC), not
    /// `None` and not a silently-wrong 02:00.
    #[test]
    fn dst_spring_forward_gap_resolves_past_the_missing_hour() {
        let now = Berlin
            .with_ymd_and_hms(2024, 3, 30, 23, 30, 0)
            .earliest()
            .expect("valid instant before the transition");
        let next = next_run_at(now, 2).expect("computable across the gap");

        assert_eq!(
            next.to_utc(),
            Utc.with_ymd_and_hms(2024, 3, 31, 1, 0, 0)
                .earliest()
                .expect("valid instant")
        );
        assert_eq!(format!("{}", next.format("%H:%M %Z")), "03:00 CEST");
    }

    /// Real `Europe/Berlin` fall-back: local 02:00-02:59 on 2024-10-27
    /// happens twice (03:00 CEST steps back to 02:00 CET). `sync_hour_local
    /// = 2` must resolve to the *earlier* of the two (02:00 CEST, still
    /// UTC+2) rather than `None` or the later occurrence.
    #[test]
    fn dst_fall_back_fold_resolves_to_the_earlier_instant() {
        let now = Berlin
            .with_ymd_and_hms(2024, 10, 26, 23, 0, 0)
            .earliest()
            .expect("valid instant before the transition");
        let next = next_run_at(now, 2).expect("computable across the fold");

        assert_eq!(
            next.to_utc(),
            Utc.with_ymd_and_hms(2024, 10, 27, 0, 0, 0)
                .earliest()
                .expect("valid instant")
        );
        assert_eq!(format!("{}", next.format("%H:%M %Z")), "02:00 CEST");
    }

    /// The computed sleep duration is always positive and small once the
    /// hour is only a couple of seconds away -- the exact property
    /// `Scheduler::run_one_cycle` leans on to turn "now" plus the
    /// configured hour into a `tokio::time::sleep` argument
    /// (`tests/scheduler_fires.rs` exercises this end to end through a
    /// real `Scheduler`).
    #[test]
    fn sleep_duration_to_a_near_target_is_positive_and_short() {
        let now = Utc
            .with_ymd_and_hms(2026, 6, 15, 3, 59, 58)
            .earliest()
            .expect("valid instant");
        let next = next_run_at(now, 4).expect("computable");
        let delta: TimeDelta = next - now;
        assert_eq!(
            delta.to_std().expect("positive duration"),
            StdDuration::from_secs(2)
        );
    }
}
