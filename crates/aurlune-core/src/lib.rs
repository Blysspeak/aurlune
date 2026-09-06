//! aurlune-core: catalogue, Yandex client, sync engine, protocol types; no desktop I/O.

pub mod catalogue;
pub mod config;
pub mod lang;
pub mod paths;
pub mod protocol;
pub mod select;
pub mod sync;
pub mod yandex;

#[cfg(feature = "client")]
pub mod client;
