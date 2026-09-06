//! `lune mcp install` (contracts/cli.md: "register in ~/.claude.json").
//!
//! research.md R7: "Installed globally by `lune mcp install`, which writes
//! the entry into `~/.claude.json` `mcpServers.aurlune = {command:
//! "aurlune-mcp"}` (or prints the `claude mcp add` line if the file is
//! absent)." contracts/mcp-tools.md names the server `aurlune` and the
//! binary `aurlune-mcp` -- this file never launches that binary, only
//! registers it.
//!
//! Unlike every other command here this one never touches the control
//! socket at all (same shape as `commands::daemon`'s four actions): it is
//! a plain, synchronous file edit, so `run`/`install_at` are not `async`.
//!
//! Deviation beyond the one file this task names: `commands/mod.rs`'s
//! `mod mcp;` had to become `pub mod mcp;` and `main.rs` gained a
//! `SubCommand::Mcp` arm -- a crate-root module cannot call into a private
//! sibling module (`E0603`, confirmed the same way for T029's `daemon` and
//! T035's `history`/`like`/`queue`/`search`; see those au notes). Both
//! edits are the minimum needed to make `lune mcp install` reachable at
//! all from the built binary.
//!
//! Idempotency (the proof's three cases): the file is absent (print the
//! `claude mcp add` line, create nothing); present without `aurlune`
//! registered (merge the entry in, preserving every other key
//! byte-for-byte via `serde_json::Value`); present with `aurlune` already
//! registered (no-op, file untouched).

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use clap::Subcommand;
use serde_json::{Map, Value, json};

/// `lune mcp <action>` (contracts/cli.md: "`lune mcp install`").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum McpCommand {
    /// Idempotently register `aurlune-mcp` under `mcpServers.aurlune` in
    /// `~/.claude.json`, or print the `claude mcp add` line if that file
    /// does not exist yet.
    Install,
}

/// Server name and launch command from contracts/mcp-tools.md / research.md
/// R7: `mcpServers.aurlune = {command: "aurlune-mcp"}`.
const SERVER_NAME: &str = "aurlune";
const SERVER_COMMAND: &str = "aurlune-mcp";

/// What `install_at` did, so `install`/tests can tell the three cases
/// apart without parsing printed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The config file did not exist; nothing was written.
    FileAbsent,
    /// The config file already had `mcpServers.aurlune`; left untouched.
    AlreadyInstalled,
    /// `mcpServers.aurlune` was added (creating `mcpServers` too, if it
    /// was missing) and the file was rewritten.
    Installed,
}

/// Runs the requested `lune mcp` action.
pub fn run(command: McpCommand) -> ExitCode {
    match command {
        McpCommand::Install => install(),
    }
}

/// Resolves `~/.claude.json` and reports what happened.
fn install() -> ExitCode {
    let Some(home) = dirs::home_dir() else {
        eprintln!("error: no home directory (HOME not set)");
        return ExitCode::FAILURE;
    };
    report(install_at(&home.join(".claude.json")))
}

/// Prints the human-readable outcome and maps it onto contracts/cli.md's
/// flat `0` for this row (any failure -- an unreadable or non-object
/// config file -- is the generic `1`, the one code this row does not
/// reserve for something else).
fn report(outcome: Result<Outcome, String>) -> ExitCode {
    match outcome {
        Ok(Outcome::FileAbsent) => {
            println!("claude mcp add {SERVER_NAME} {SERVER_COMMAND}");
            ExitCode::SUCCESS
        }
        Ok(Outcome::AlreadyInstalled) => {
            println!("{SERVER_NAME} is already registered in ~/.claude.json");
            ExitCode::SUCCESS
        }
        Ok(Outcome::Installed) => {
            println!("registered {SERVER_NAME} ({SERVER_COMMAND}) in ~/.claude.json");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Core, path-injectable logic (path overridable for tests, per this
/// task's description): merges `mcpServers.aurlune` into the JSON object
/// at `path`, touching no other key.
fn install_at(path: &Path) -> Result<Outcome, String> {
    if !path.exists() {
        return Ok(Outcome::FileAbsent);
    }

    let raw = fs::read_to_string(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let mut root: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;

    let servers = root_obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| format!("{}: mcpServers is not a JSON object", path.display()))?;

    if servers_obj.contains_key(SERVER_NAME) {
        return Ok(Outcome::AlreadyInstalled);
    }
    servers_obj.insert(
        SERVER_NAME.to_string(),
        json!({ "command": SERVER_COMMAND }),
    );

    let mut serialized = serde_json::to_string_pretty(&root)
        .map_err(|error| format!("failed to serialise {}: {error}", path.display()))?;
    serialized.push('\n');
    fs::write(path, serialized)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    Ok(Outcome::Installed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn absent_file_reports_file_absent_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");

        assert_eq!(install_at(&path).unwrap(), Outcome::FileAbsent);
        assert!(!path.exists());
    }

    #[test]
    fn present_without_aurlune_merges_entry_and_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        fs::write(
            &path,
            r#"{"otherSetting": true, "mcpServers": {"other-server": {"command": "other"}}}"#,
        )
        .unwrap();

        assert_eq!(install_at(&path).unwrap(), Outcome::Installed);

        let written = read_json(&path);
        assert_eq!(written["otherSetting"], json!(true));
        assert_eq!(
            written["mcpServers"]["other-server"]["command"],
            json!("other")
        );
        assert_eq!(
            written["mcpServers"]["aurlune"]["command"],
            json!("aurlune-mcp")
        );
    }

    #[test]
    fn present_without_mcp_servers_key_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        fs::write(&path, r#"{"otherSetting": true}"#).unwrap();

        assert_eq!(install_at(&path).unwrap(), Outcome::Installed);

        let written = read_json(&path);
        assert_eq!(written["otherSetting"], json!(true));
        assert_eq!(
            written["mcpServers"]["aurlune"]["command"],
            json!("aurlune-mcp")
        );
    }

    #[test]
    fn already_installed_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let original = r#"{"mcpServers":{"aurlune":{"command":"aurlune-mcp","extra":1}}}"#;
        fs::write(&path, original).unwrap();

        assert_eq!(install_at(&path).unwrap(), Outcome::AlreadyInstalled);

        // Untouched byte-for-byte, not just semantically equal, proving
        // this really is a no-op and not a rewrite that happens to match.
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn non_object_root_is_an_error_not_a_silent_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        fs::write(&path, "[1, 2, 3]").unwrap();

        assert!(install_at(&path).is_err());
        // The unparsable-as-expected file must survive untouched.
        assert_eq!(fs::read_to_string(&path).unwrap(), "[1, 2, 3]");
    }
}
