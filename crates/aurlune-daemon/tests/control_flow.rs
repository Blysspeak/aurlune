//! Proof for T020: the daemon skeleton (`aurluned::serve`) driven
//! end-to-end through `aurlune_core::client` -- lock file, `control.sock`
//! bind, newline-delimited dispatch of `ping` / `sync.run` / `sync.status`,
//! and a `subscribe` connection that sees the resulting `sync` events --
//! all in-process on a temp runtime dir. `sync.run` talks to a local
//! `wiremock` server standing in for the Yandex Music API; this test never
//! touches the real network.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aurlune_core::catalogue::db;
use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{Command, EventKind};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use futures::StreamExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Polls `connect` with autostart disabled (this test starts `aurluned`
/// itself in-process; autostart's "spawn a subprocess" path must never
/// fire here) until the daemon's bind of `control.sock` is visible, or
/// panics past a generous deadline.
async fn wait_for_socket(socket_path: &Path) -> aurlune_core::client::Client {
    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(client) = connect(socket_path, &options).await {
            return client;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon never bound its control socket at {}",
            socket_path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn ping_sync_run_sync_status_and_subscribe_round_trip_in_process() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");
    let lock_path = runtime_dir.path().join("daemon.lock");

    let db_dir = tempfile::tempdir().expect("temp db dir");
    let pool = db::open(db_dir.path().join("aurlune.db"))
        .await
        .expect("open temp catalogue db");

    let collection_dir = tempfile::tempdir().expect("temp collection dir");
    let covers_dir = tempfile::tempdir().expect("temp covers dir");

    // `/account/status` returning 404 fails `SyncRunner::run` fast (a
    // non-5xx status is not retried, see `yandex/client.rs`'s
    // `send_with_retry`), so this proof stays fast and deterministic
    // without ever reaching the real Yandex Music API.
    let yandex_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&yandex_server)
        .await;

    let yandex = YandexClient::with_base_url("test-token", yandex_server.uri())
        .expect("build YandexClient against the local mock server");
    let sync_runner = Arc::new(
        SyncRunner::new(
            pool.clone(),
            yandex,
            "test-token".to_string(),
            collection_dir.path().to_path_buf(),
            covers_dir.path().to_path_buf(),
        )
        .expect("build SyncRunner"),
    );

    let config = DaemonConfig {
        socket_path: socket_path.clone(),
        lock_path,
        pool,
        sync_runner,
    };

    let daemon = tokio::spawn(async move {
        let _ = aurluned::serve(config).await;
    });

    // ping
    let mut client = wait_for_socket(&socket_path).await;
    let ping = client
        .request(Command::Ping, ClientKind::Cli)
        .await
        .expect("ping request");
    assert!(ping.ok, "ping response: {ping:?}");
    assert!(
        ping.data
            .as_ref()
            .and_then(|data| data.get("version"))
            .is_some(),
        "ping data must carry a version: {ping:?}"
    );

    // subscribe to `sync` events on its own connection, ahead of sync.run,
    // so the daemon-side broadcast receiver exists before anything can fire.
    let events_client = wait_for_socket(&socket_path).await;
    let (ack, mut events) = events_client
        .subscribe(vec![EventKind::Sync], ClientKind::Cli)
        .await
        .expect("subscribe to sync events");
    assert!(ack.ok, "subscribe ack: {ack:?}");

    // sync.run (blocks this connection until the run finishes -- see
    // `sync_run_response`'s doc in control.rs)
    let run_response = client
        .request(Command::SyncRun, ClientKind::Cli)
        .await
        .expect("sync.run request");
    assert!(run_response.ok, "sync.run response: {run_response:?}");
    let run_id = run_response
        .data
        .as_ref()
        .and_then(|data| data.get("run_id"))
        .and_then(|value| value.as_i64())
        .expect("sync.run response must carry a run_id");

    // sync.status must report the same run, failed fast on the mocked 404.
    let status_response = client
        .request(Command::SyncStatus, ClientKind::Cli)
        .await
        .expect("sync.status request");
    assert!(
        status_response.ok,
        "sync.status response: {status_response:?}"
    );
    let data = status_response
        .data
        .expect("sync.status must carry the last run");
    assert_eq!(data["id"].as_i64(), Some(run_id));
    assert_eq!(data["trigger"].as_str(), Some("manual"));
    assert_eq!(data["outcome"].as_str(), Some("failed"));

    // the subscribed connection must have seen the run start and finish.
    let mut saw_started = false;
    let mut saw_finished = false;
    while !saw_finished {
        let event = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("a sync event before the timeout")
            .expect("the event stream must not end before 'finished'")
            .expect("event line must decode");
        assert_eq!(event.event, EventKind::Sync);
        match event.data["phase"].as_str() {
            Some("started") => saw_started = true,
            Some("finished") => {
                assert_eq!(event.data["outcome"].as_str(), Some("failed"));
                saw_finished = true;
            }
            _ => {}
        }
    }
    assert!(saw_started, "subscriber must see the run start");

    daemon.abort();
}
