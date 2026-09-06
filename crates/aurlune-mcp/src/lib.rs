//! `aurlune-mcp`'s library half: just enough to let `tests/mcp_tools.rs`
//! build an [`tools::AurluneServer`] in-process and pair it with an rmcp
//! client over an in-memory transport, without spawning the compiled
//! binary as a subprocess. `main.rs` (the actual `aurlune-mcp` binary)
//! depends on this crate the same way the test does.

pub mod tools;
