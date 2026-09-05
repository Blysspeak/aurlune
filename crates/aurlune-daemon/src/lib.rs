//! Library entry for `aurluned`, shared by the binary (`main.rs`) and
//! integration tests: tests drive [`serve`] in-process on a temp runtime
//! dir instead of spawning the real binary as a subprocess
//! (`tests/control_flow.rs`, T020).
//!
//! `scheduler.rs` is still empty at this task -- a later phase fills it
//! in; until then the control socket only understands the commands
//! `control.rs` documents (Phase 4/T025 onward wires `player`'s commands
//! through it).
//!
//! `player` and `notify` are `pub` (T024) so integration tests
//! (`tests/player_flow.rs`) can construct a [`player::Player`] against a
//! [`notify::NoopNotifier`] double without a real D-Bus session, the same
//! way `mpris`/`mpv` already are.

pub mod control;
pub mod mpris;
pub mod mpv;
pub mod notify;
pub mod player;
mod scheduler;

pub use control::{DaemonConfig, DaemonError, serve};
