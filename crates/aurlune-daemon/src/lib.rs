//! Library entry for `aurluned`, shared by the binary (`main.rs`) and
//! integration tests: tests drive [`serve`] in-process on a temp runtime
//! dir instead of spawning the real binary as a subprocess
//! (`tests/control_flow.rs`, T020).
//!
//! `player` and `notify` are `pub` (T024) so integration tests
//! (`tests/player_flow.rs`) can construct a [`player::Player`] against a
//! [`notify::NoopNotifier`] double without a real D-Bus session, the same
//! way `mpris`/`mpv` already are.
//!
//! `scheduler` is `pub` (T042) so `main.rs` can build and spawn a
//! [`scheduler::Scheduler`] and `tests/scheduler_fires.rs` can inject a
//! fake [`scheduler::Clock`] through [`scheduler::Scheduler::with_clock`].

pub mod control;
pub mod mpris;
pub mod mpv;
pub mod notify;
pub mod player;
pub mod scheduler;
pub mod wave;

pub use control::{DaemonConfig, DaemonError, serve};
