//! Proof for T013: the shared control-socket client (feature `client`)
//! against a fake, in-process Unix socket server — request/response,
//! `subscribe`'s event stream, and the `daemon_unavailable` path when
//! autostart is disabled and nothing is listening.

#![cfg(feature = "client")]

use std::time::Duration;

use aurlune_core::client::{ClientError, ConnectOptions, connect};
use aurlune_core::protocol::{
    ClientKind, Command, Event, EventKind, Request, Response, SubscribeArgs,
};
use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

async fn read_json_line<T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<OwnedReadHalf>,
) -> T {
    let mut raw = String::new();
    let n = reader
        .read_line(&mut raw)
        .await
        .expect("read a line from the client");
    assert!(n > 0, "client closed the connection before sending a line");
    serde_json::from_str(raw.trim_end()).expect("parse the client's line as JSON")
}

async fn write_json_line<T: serde::Serialize>(writer: &mut OwnedWriteHalf, value: &T) {
    let mut line = serde_json::to_string(value).expect("serialise a line for the client");
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .expect("write a line to the client");
    writer.flush().await.expect("flush the line to the client");
}

#[tokio::test]
async fn request_response_round_trips_over_fake_socket() {
    let dir = tempfile::tempdir().expect("create temp dir for the fake socket");
    let socket_path = dir.path().join("control.sock");

    let listener = UnixListener::bind(&socket_path).expect("bind fake control socket");
    let server = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.expect("accept the client");
        let (read_half, write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut writer = write_half;

        let request: Request = read_json_line(&mut reader).await;
        assert_eq!(request.command, Command::Ping);
        assert_eq!(request.client, ClientKind::Cli);

        let response = Response::ok(
            request.id,
            serde_json::json!({"version": "0.1.0", "uptime_s": 42}),
        );
        write_json_line(&mut writer, &response).await;
    });

    // Nothing to autostart: the listener above is already bound, so the
    // very first connect attempt must succeed.
    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };
    let mut client = connect(&socket_path, &options)
        .await
        .expect("connect to the fake socket");

    let response = client
        .request(Command::Ping, ClientKind::Cli)
        .await
        .expect("ping request");

    assert!(response.ok, "daemon reply must be ok");
    assert_eq!(
        response.data,
        Some(serde_json::json!({"version": "0.1.0", "uptime_s": 42}))
    );

    server.await.expect("fake server task must not panic");
}

#[tokio::test]
async fn subscribe_yields_events_pushed_after_the_ack() {
    let dir = tempfile::tempdir().expect("create temp dir for the fake socket");
    let socket_path = dir.path().join("control.sock");

    let listener = UnixListener::bind(&socket_path).expect("bind fake control socket");
    let server = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.expect("accept the client");
        let (read_half, write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut writer = write_half;

        let request: Request = read_json_line(&mut reader).await;
        assert_eq!(
            request.command,
            Command::Subscribe(SubscribeArgs {
                events: vec![EventKind::Track]
            })
        );

        write_json_line(
            &mut writer,
            &Response::ok(request.id, serde_json::json!({})),
        )
        .await;

        let event = Event {
            event: EventKind::Track,
            data: serde_json::json!({"id": 1, "title": "Sample"}),
        };
        write_json_line(&mut writer, &event).await;

        // Closing the connection is what ends the client's event stream.
        drop(writer);
    });

    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };
    let client = connect(&socket_path, &options)
        .await
        .expect("connect to the fake socket");

    let (ack, mut events) = client
        .subscribe(vec![EventKind::Track], ClientKind::Cli)
        .await
        .expect("subscribe");
    assert!(ack.ok, "subscribe ack must be ok");

    let first = events
        .next()
        .await
        .expect("one event before the stream ends")
        .expect("event line decodes");
    assert_eq!(first.event, EventKind::Track);
    assert_eq!(first.data, serde_json::json!({"id": 1, "title": "Sample"}));

    assert!(
        events.next().await.is_none(),
        "stream ends once the server closes the connection"
    );

    server.await.expect("fake server task must not panic");
}

#[tokio::test]
async fn connect_reports_daemon_unavailable_when_autostart_disabled() {
    let dir = tempfile::tempdir().expect("create temp dir for the fake socket");
    // Deliberately never bound: no daemon is listening here.
    let socket_path = dir.path().join("control.sock");

    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };

    let started = std::time::Instant::now();
    let result = connect(&socket_path, &options).await;
    let elapsed = started.elapsed();

    // Matched by hand rather than via a `Debug`-formatted assert message:
    // the success arm would hold a `Client`, which has no `Debug` impl
    // (it wraps live socket halves), so `{result:?}` would not compile.
    match result {
        Err(ClientError::DaemonUnavailable { autostart: false }) => {}
        Err(other) => panic!("expected daemon_unavailable, got a different error: {other}"),
        Ok(_) => panic!("expected daemon_unavailable, got a connected client"),
    }
    assert!(
        elapsed < Duration::from_millis(500),
        "autostart disabled must fail fast without the 3 s retry loop, took {elapsed:?}"
    );
}
