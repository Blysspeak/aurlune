//! `lune daemon install|start|stop|status`: manage the `aurluned` systemd
//! user service (contracts/cli.md; unit template from `contrib/aurluned.service`,
//! T004; research.md: "`lune daemon install` writes a systemd user unit
//! `aurluned.service` (`WantedBy=default.target`) so the daemon survives
//! logout/login").
//!
//! This is a different animal from `lune status` (`crate::commands::status`,
//! which asks the *running* `aurluned` for its state over the control
//! socket): these four actions only ever talk to `systemctl --user`, never
//! to the control socket, and never autostart anything -- there is nothing
//! to autostart into before `install` has placed the unit file.
//!
//! Exit codes: contracts/cli.md names only `0` for this row. Any failure
//! (a `systemctl` invocation that exits non-zero, or an I/O error writing
//! the unit file) is reported on the generic `1` -- the one code this row
//! does not reserve for something else.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;
use tokio::process::Command as ProcessCommand;

/// `lune daemon <action>` (contracts/cli.md: "`lune daemon
/// install|start|stop|status`").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum DaemonCommand {
    /// Write the systemd user unit and enable it (survives logout/login),
    /// without starting it yet.
    Install,
    /// `systemctl --user start aurluned.service`.
    Start,
    /// `systemctl --user stop aurluned.service`.
    Stop,
    /// `systemctl --user status aurluned.service`.
    Status,
}

/// systemd user unit name `aurluned` installs itself under.
const UNIT_NAME: &str = "aurluned.service";

/// Embedded at compile time from `contrib/aurluned.service` (T004) so
/// `lune daemon install` does not depend on that file's presence next to
/// the installed binary -- the CLI carries its own copy.
const UNIT_CONTENTS: &str = include_str!("../../../../contrib/aurluned.service");

/// Runs the requested `lune daemon` action.
pub async fn run(command: DaemonCommand) -> ExitCode {
    match command {
        DaemonCommand::Install => install().await,
        DaemonCommand::Start => systemctl(&["--user", "start", UNIT_NAME]).await,
        DaemonCommand::Stop => systemctl(&["--user", "stop", UNIT_NAME]).await,
        DaemonCommand::Status => systemctl(&["--user", "status", UNIT_NAME]).await,
    }
}

/// Writes the embedded unit to `$XDG_CONFIG_HOME/systemd/user/aurluned.service`
/// (creating parent directories as needed), then `daemon-reload`s and
/// `enable`s it so it is picked up by a later `lune daemon start` and
/// survives logout/login. Does not start it -- that is a separate action
/// per contracts/cli.md's quickstart (`lune daemon install && lune daemon
/// start`).
async fn install() -> ExitCode {
    let unit_path = match systemd_user_unit_path() {
        Ok(path) => path,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(parent) = unit_path.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        eprintln!("error: failed to create {}: {error}", parent.display());
        return ExitCode::FAILURE;
    }
    if let Err(error) = tokio::fs::write(&unit_path, UNIT_CONTENTS).await {
        eprintln!("error: failed to write {}: {error}", unit_path.display());
        return ExitCode::FAILURE;
    }
    println!("installed {}", unit_path.display());

    let reload = systemctl(&["--user", "daemon-reload"]).await;
    if reload != ExitCode::SUCCESS {
        return reload;
    }
    systemctl(&["--user", "enable", UNIT_NAME]).await
}

/// `$XDG_CONFIG_HOME/systemd/user/aurluned.service`, falling back to
/// `$HOME/.config` the same way the XDG base-directory spec (and every
/// other base-dir lookup in `aurlune_core::config`) does.
fn systemd_user_unit_path() -> Result<PathBuf, &'static str> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or("no config directory (XDG_CONFIG_HOME / HOME not set)")?;
    Ok(config_home.join("systemd").join("user").join(UNIT_NAME))
}

/// Runs `systemctl <args>`, forwarding its stdout/stderr verbatim, and maps
/// its exit status onto this contract's `0`/`1`. A failure to even launch
/// `systemctl` (missing binary, no systemd session) reports the same `1`.
async fn systemctl(args: &[&str]) -> ExitCode {
    match ProcessCommand::new("systemctl").args(args).output().await {
        Ok(output) => {
            print!("{}", String::from_utf8_lossy(&output.stdout));
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            if output.status.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("error: failed to run systemctl {}: {error}", args.join(" "));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises the tests below that mutate `XDG_CONFIG_HOME` / `HOME`,
    /// mirroring the guard pattern `aurlune_core::config` and
    /// `crate::client` use for the same reason: `cargo test` runs unit
    /// tests on multiple threads and env vars are process-global.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[test]
    fn unit_contents_embed_the_contrib_template() {
        assert!(UNIT_CONTENTS.contains("ExecStart=%h/.local/bin/aurluned"));
        assert!(UNIT_CONTENTS.contains("WantedBy=default.target"));
    }

    #[test]
    fn unit_path_prefers_xdg_config_home() {
        let _guard = lock();
        let saved_xdg = std::env::var_os("XDG_CONFIG_HOME");
        // Safety: `_guard` holds `ENV_LOCK` for this whole scope.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/tmp/aurlune-test-config") };

        assert_eq!(
            systemd_user_unit_path().unwrap(),
            PathBuf::from("/tmp/aurlune-test-config/systemd/user/aurluned.service")
        );

        match saved_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
    }

    #[test]
    fn unit_path_falls_back_to_home_dot_config() {
        let _guard = lock();
        let saved_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let saved_home = std::env::var_os("HOME");
        // Safety: `_guard` holds `ENV_LOCK` for this whole scope.
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::set_var("HOME", "/tmp/aurlune-test-home");
        }

        assert_eq!(
            systemd_user_unit_path().unwrap(),
            PathBuf::from("/tmp/aurlune-test-home/.config/systemd/user/aurluned.service")
        );

        match saved_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
        match saved_home {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}
