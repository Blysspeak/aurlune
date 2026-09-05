//! Proof for T029's autostart half: `lune status` (any request-issuing
//! command exercises the same path through `crate::client::connect_or_report`
//! -> `aurlune_core::client::connect`) with no control socket bound yet and
//! `AURLUNE_DAEMON_BIN` pointed at a stub script that binds it after being
//! spawned.
//!
//! `cli_sync.rs` (T021) already proves the *negative* half of this contract
//! (`AURLUNE_DAEMON_BIN` pointed at a path that cannot exist -> exit `7`,
//! "daemon unavailable"). This file proves the positive half: a real spawn
//! that lands a live socket makes the very same code path succeed, which is
//! the only way to tell "autostart wiring is present" from "autostart
//! wiring silently does nothing".
//!
//! The stub is a `python3` script written to a temp file at test time
//! (`python3` is present on every platform this workspace targets --
//! Arch dev box and `ubuntu-latest` CI). It reads `XDG_RUNTIME_DIR` from
//! its own environment (inherited from the `lune` process that spawns it,
//! which inherited it from this test), binds
//! `$XDG_RUNTIME_DIR/aurlune/control.sock` -- the exact default path
//! `aurlune_core::config::control_socket_path()` resolves to, so `--socket`
//! is deliberately *not* passed here -- and answers exactly one request
//! with a canned `status` response.

use std::path::Path;
use std::process::Output;

/// The stub daemon: binds the default control socket under
/// `$XDG_RUNTIME_DIR/aurlune/control.sock`, serves one request with a
/// canned `status` reply (echoing the request's own `id`), then exits.
const STUB_DAEMON_PY: &str = r#"#!/usr/bin/env python3
import json
import os
import socket

runtime_dir = os.environ["XDG_RUNTIME_DIR"]
socket_dir = os.path.join(runtime_dir, "aurlune")
os.makedirs(socket_dir, exist_ok=True)
socket_path = os.path.join(socket_dir, "control.sock")
try:
    os.unlink(socket_path)
except FileNotFoundError:
    pass

server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
server.bind(socket_path)
server.listen(1)

conn, _ = server.accept()
buf = b""
while b"\n" not in buf:
    chunk = conn.recv(4096)
    if not chunk:
        break
    buf += chunk

request = json.loads(buf.split(b"\n", 1)[0].decode("utf-8"))
response = {
    "id": request["id"],
    "ok": True,
    "data": {
        "daemon": True,
        "mpv": False,
        "filter": False,
        "disk": {"used": 0, "budget": 0},
        "last_sync": None,
        "token_ok": True,
    },
}
conn.sendall((json.dumps(response) + "\n").encode("utf-8"))
conn.close()
server.close()
"#;

/// Writes the stub script under `dir`, marks it executable, and returns its
/// path (suitable for `AURLUNE_DAEMON_BIN`).
fn write_stub_daemon(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("stub-aurluned.py");
    std::fs::write(&path, STUB_DAEMON_PY).expect("write stub daemon script");
    let mut perms = std::fs::metadata(&path)
        .expect("stat stub daemon script")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod stub daemon script");
    path
}

/// Runs the real `lune` binary with `args`, `HOME` and `XDG_RUNTIME_DIR`
/// pinned at per-test tempdirs, and `AURLUNE_DAEMON_BIN` pointed at
/// `daemon_bin`. Deliberately no `--socket` flag: autostart's spawned
/// process and this `lune` process must agree on the *default* socket path,
/// which only happens through `XDG_RUNTIME_DIR`.
async fn run_lune(home: &Path, runtime_dir: &Path, daemon_bin: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_lune"))
        .args(args)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("AURLUNE_DAEMON_BIN", daemon_bin)
        .output()
        .await
        .expect("spawn lune")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn status_autostarts_daemon_via_aurlune_daemon_bin_and_exits_0() {
    let home = tempfile::tempdir().expect("temp home");
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let scripts_dir = tempfile::tempdir().expect("temp scripts dir");
    let stub = write_stub_daemon(scripts_dir.path());

    // No socket exists yet at this point: `lune`'s first connect attempt is
    // guaranteed to fail, which is what drives it into the autostart path
    // (`aurlune_core::client::connect`) that spawns `AURLUNE_DAEMON_BIN`.
    assert!(!runtime_dir.path().join("aurlune/control.sock").exists());

    let output = run_lune(home.path(), runtime_dir.path(), &stub, &["status"]).await;

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("daemon: up"), "{out}");
    assert!(out.contains("token: ok"), "{out}");
}
