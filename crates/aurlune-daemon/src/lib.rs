//! Library entry for `aurluned`, shared by the binary (`main.rs`) and
//! integration tests: tests drive [`serve`] in-process on a temp runtime
//! dir instead of spawning the real binary as a subprocess
//! (`tests/control_flow.rs`, T020).
//!
//! `mpv.rs`, `player.rs`, `mpris.rs`, `notify.rs` and `scheduler.rs` are
//! still empty at this task -- Phase 4 (T023 onward) fills them in; until
//! then the control socket only understands the commands `control.rs`
//! documents.

pub mod control;
mod mpris;
mod mpv;
mod notify;
mod player;
mod scheduler;

pub use control::{DaemonConfig, DaemonError, serve};
