//! XDG paths, socket/lock/db locations, `~/.config/ym/token` read and validation.
//!
//! Every path here is derived from the `dirs` crate, which re-reads
//! `HOME` / `XDG_RUNTIME_DIR` / `XDG_DATA_HOME` / `XDG_CACHE_HOME` on every
//! call (no caching), so tests can point them at a tempdir by overriding
//! the environment before calling into this module.

use std::path::{Path, PathBuf};

/// Accepted Yandex Music OAuth token prefixes (`^y[0-3]_`), checked without
/// a regex crate.
const TOKEN_PREFIXES: [&str; 4] = ["y0_", "y1_", "y2_", "y3_"];

/// Failure resolving a base directory or reading/validating the token file.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// `XDG_RUNTIME_DIR` is unset (or not an absolute path).
    #[error("XDG_RUNTIME_DIR is not set")]
    NoRuntimeDir,
    /// Neither `XDG_DATA_HOME` nor `HOME` could be resolved.
    #[error("no data directory (XDG_DATA_HOME / HOME not set)")]
    NoDataDir,
    /// Neither `XDG_CACHE_HOME` nor `HOME` could be resolved.
    #[error("no cache directory (XDG_CACHE_HOME / HOME not set)")]
    NoCacheDir,
    /// `HOME` could not be resolved.
    #[error("HOME is not set")]
    NoHomeDir,
    /// The token file could not be read (missing, permissions, ...).
    #[error("failed to read token file {path}: {source}")]
    ReadToken {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The token file's contents do not match `^y[0-3]_`.
    #[error(
        "token in {path} does not look like a Yandex Music OAuth token (expected a y0_/y1_/y2_/y3_ prefix)"
    )]
    InvalidToken { path: PathBuf },
}

/// `$XDG_RUNTIME_DIR/aurlune`, the shared parent of the runtime sockets and
/// the daemon lock.
fn runtime_subdir() -> Result<PathBuf, ConfigError> {
    dirs::runtime_dir()
        .map(|dir| dir.join("aurlune"))
        .ok_or(ConfigError::NoRuntimeDir)
}

/// Path to the daemon's control socket: `$XDG_RUNTIME_DIR/aurlune/control.sock`.
pub fn control_socket_path() -> Result<PathBuf, ConfigError> {
    Ok(runtime_subdir()?.join("control.sock"))
}

/// Path to mpv's JSON IPC socket: `$XDG_RUNTIME_DIR/aurlune/mpv.sock`.
pub fn mpv_socket_path() -> Result<PathBuf, ConfigError> {
    Ok(runtime_subdir()?.join("mpv.sock"))
}

/// Path to the daemon's exclusive lock file: `$XDG_RUNTIME_DIR/aurlune/daemon.lock`.
pub fn daemon_lock_path() -> Result<PathBuf, ConfigError> {
    Ok(runtime_subdir()?.join("daemon.lock"))
}

/// Path to the sqlite catalogue: `$XDG_DATA_HOME/aurlune/aurlune.db`.
pub fn database_path() -> Result<PathBuf, ConfigError> {
    dirs::data_dir()
        .map(|dir| dir.join("aurlune").join("aurlune.db"))
        .ok_or(ConfigError::NoDataDir)
}

/// Directory for cached cover art: `$XDG_CACHE_HOME/aurlune/covers`.
pub fn covers_dir() -> Result<PathBuf, ConfigError> {
    dirs::cache_dir()
        .map(|dir| dir.join("aurlune").join("covers"))
        .ok_or(ConfigError::NoCacheDir)
}

/// The cached cover of `track_id` inside `covers_dir`: `<track_id>.jpg`.
/// The one place that names this file, shared by the sync downloader that
/// writes it and the player that hands it to MPRIS and notifications.
pub fn cover_file(covers_dir: &Path, track_id: i64) -> PathBuf {
    covers_dir.join(format!("{track_id}.jpg"))
}

/// Path to the Yandex Music OAuth token file: `~/.config/ym/token`.
///
/// Deliberately anchored on `HOME` rather than `XDG_CONFIG_HOME`: this is
/// the literal, historical path the owner's token lives at, not an
/// XDG-configurable one.
pub fn token_path() -> Result<PathBuf, ConfigError> {
    dirs::home_dir()
        .map(|home| home.join(".config").join("ym").join("token"))
        .ok_or(ConfigError::NoHomeDir)
}

/// Reads and validates the OAuth token at [`token_path`].
///
/// Surrounding whitespace (a trailing newline is common when the file was
/// created with `echo` or an editor) is trimmed before the `^y[0-3]_`
/// prefix check.
pub fn read_token() -> Result<String, ConfigError> {
    read_token_at(&token_path()?)
}

/// Reads and validates a token file at an explicit path.
fn read_token_at(path: &Path) -> Result<String, ConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::ReadToken {
        path: path.to_path_buf(),
        source,
    })?;
    let trimmed = raw.trim();
    if has_token_prefix(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(ConfigError::InvalidToken {
            path: path.to_path_buf(),
        })
    }
}

/// Checks the `^y[0-3]_` prefix without a regex crate.
fn has_token_prefix(token: &str) -> bool {
    TOKEN_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises every test in this module that mutates process
    /// environment variables (`HOME`, `XDG_*`), since `std::env::set_var`
    /// affects the whole process and `cargo test` runs unit tests on
    /// multiple threads by default.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// RAII guard: saves the prior value of each named env var, sets the
    /// new one, and restores the prior value (or removes the var if it was
    /// unset) on drop. Must be constructed while holding `ENV_LOCK`.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, &Path)]) -> Self {
            let saved = vars
                .iter()
                .map(|(name, _)| (*name, std::env::var(name).ok()))
                .collect();
            for (name, value) in vars {
                // Safety: caller holds `ENV_LOCK` for the guard's whole
                // lifetime, so no other thread in this process observes a
                // torn write.
                unsafe { std::env::set_var(name, value) };
            }
            EnvGuard { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    // Safety: see `EnvGuard::set`.
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn control_mpv_lock_paths_join_runtime_dir() {
        let _guard = lock();
        let runtime = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("XDG_RUNTIME_DIR", runtime.path())]);

        assert_eq!(
            control_socket_path().unwrap(),
            runtime.path().join("aurlune/control.sock")
        );
        assert_eq!(
            mpv_socket_path().unwrap(),
            runtime.path().join("aurlune/mpv.sock")
        );
        assert_eq!(
            daemon_lock_path().unwrap(),
            runtime.path().join("aurlune/daemon.lock")
        );
    }

    #[test]
    fn runtime_dir_missing_is_an_error() {
        let _guard = lock();
        let _env = EnvGuard::set(&[("XDG_RUNTIME_DIR", Path::new(""))]);
        // An empty value is not an absolute path, so `dirs` treats it as unset.
        assert!(matches!(
            control_socket_path(),
            Err(ConfigError::NoRuntimeDir)
        ));
    }

    #[test]
    fn database_path_joins_data_dir() {
        let _guard = lock();
        let data = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("XDG_DATA_HOME", data.path())]);

        assert_eq!(
            database_path().unwrap(),
            data.path().join("aurlune/aurlune.db")
        );
    }

    #[test]
    fn covers_dir_joins_cache_dir() {
        let _guard = lock();
        let cache = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("XDG_CACHE_HOME", cache.path())]);

        assert_eq!(covers_dir().unwrap(), cache.path().join("aurlune/covers"));
    }

    #[test]
    fn cover_file_is_the_track_id_as_jpg_inside_covers_dir() {
        assert_eq!(
            cover_file(Path::new("/cache/aurlune/covers"), 80_958_809),
            PathBuf::from("/cache/aurlune/covers/80958809.jpg")
        );
    }

    #[test]
    fn token_path_is_under_home_config_ym() {
        let _guard = lock();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("HOME", home.path())]);

        assert_eq!(token_path().unwrap(), home.path().join(".config/ym/token"));
    }

    #[test]
    fn read_token_trims_trailing_newline() {
        let _guard = lock();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("HOME", home.path())]);
        let ym_dir = home.path().join(".config/ym");
        std::fs::create_dir_all(&ym_dir).unwrap();
        std::fs::write(ym_dir.join("token"), "y0__valid_token_body\n").unwrap();

        assert_eq!(read_token().unwrap(), "y0__valid_token_body");
    }

    #[test]
    fn read_token_rejects_garbage() {
        let _guard = lock();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("HOME", home.path())]);
        let ym_dir = home.path().join(".config/ym");
        std::fs::create_dir_all(&ym_dir).unwrap();
        std::fs::write(ym_dir.join("token"), "not-a-token").unwrap();

        assert!(matches!(
            read_token(),
            Err(ConfigError::InvalidToken { .. })
        ));
    }

    #[test]
    fn read_token_missing_file_is_an_error() {
        let _guard = lock();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[("HOME", home.path())]);

        assert!(matches!(read_token(), Err(ConfigError::ReadToken { .. })));
    }

    #[test]
    fn token_prefix_table() {
        let cases = [
            ("y0_abc", true),
            ("y1_abc", true),
            ("y2_abc", true),
            ("y3_abc", true),
            ("y4_abc", false),
            ("Y0_abc", false),
            ("abc", false),
            ("", false),
            ("y0_", true),
        ];
        for (input, expected) in cases {
            assert_eq!(
                has_token_prefix(input),
                expected,
                "input {input:?} expected {expected}"
            );
        }
    }
}
