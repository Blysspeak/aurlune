//! Live smoke test for the real Yandex Music API (T022).
//!
//! Gated by the `live` feature and `#[ignore]`d, so `cargo test --workspace`
//! (even with `--all-features`, see `ci.yml`) never touches the network:
//! the feature makes this file compile, `#[ignore]` keeps it from actually
//! running. Only an explicit
//! `cargo test -p aurlune-core --features live --test live_smoke -- --ignored`
//! hits the real API, using the owner's real OAuth token at
//! `~/.config/ym/token`.
//!
//! Proves the exact chain a real sync/download will walk, against the live
//! service rather than fixtures: account uid -> first 5 likes ->
//! download-info -> XML ticket -> derived direct URL -> the file is really
//! there. GET and HEAD only, no POST (no like/unlike here).

#![cfg(feature = "live")]

use std::path::Path;

use aurlune_core::yandex::client::YandexClient;
use aurlune_core::yandex::download::{DownloadInfo, DownloadTicket, Quality, pick_quality};
use aurlune_core::yandex::models::{AccountStatusResponse, DownloadInfoResponse, LikesResponse};

const TOKEN_PATH: &str = "/home/blyss/.config/ym/token";
const LIKES_SAMPLE: usize = 5;

fn read_token() -> String {
    let path = Path::new(TOKEN_PATH);
    std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read token at {TOKEN_PATH}: {err}"))
        .trim()
        .to_string()
}

#[tokio::test]
#[ignore = "hits the real Yandex Music API with the owner's token; run explicitly"]
async fn live_uid_likes_download_info_and_direct_url_head() {
    let token = read_token();
    let client = YandexClient::new(&token).expect("build YandexClient from the real token");

    // 1. account uid.
    let account: AccountStatusResponse = client
        .get_json("/account/status", &[])
        .await
        .expect("GET /account/status");
    let uid = account.result.account.uid;
    assert!(uid > 0, "uid must be a positive Yandex user id");

    // 2. first 5 likes.
    let likes_path = format!("/users/{uid}/likes/tracks");
    let likes: LikesResponse = client
        .get_json(&likes_path, &[])
        .await
        .expect("GET /users/{uid}/likes/tracks");
    let sample: Vec<_> = likes
        .result
        .library
        .tracks
        .into_iter()
        .take(LIKES_SAMPLE)
        .collect();
    assert!(!sample.is_empty(), "the owner's likes must be non-empty");
    let track_count = sample.len();

    // 3. one download-info fetch, for the first liked track.
    let first = &sample[0];
    let download_info_path = format!("/tracks/{}:{}/download-info", first.id, first.album_id);
    let download_info: DownloadInfoResponse = client
        .get_json(&download_info_path, &[])
        .await
        .expect("GET download-info");
    assert!(
        !download_info.result.is_empty(),
        "download-info must offer at least one codec/bitrate entry"
    );

    let candidates: Vec<DownloadInfo> = download_info
        .result
        .iter()
        .map(|entry| DownloadInfo {
            codec: entry.codec.clone(),
            bitrate_in_kbps: u32::try_from(entry.bitrate_in_kbps).unwrap_or(0),
            download_info_url: entry.download_info_url.clone(),
        })
        .collect();
    let picked =
        pick_quality(&candidates, Quality::Aac192).expect("download-info entries are non-empty");

    // 4. fetch the download-info XML and derive the direct URL from it.
    // The XML fetch and the final direct-url HEAD are outside YandexClient's
    // JSON-only `get_json`, so this test talks to them with a plain
    // reqwest::Client, same as likes.rs does for endpoints client.rs does
    // not wrap yet.
    let raw_client = reqwest::Client::new();
    let xml = raw_client
        .get(&picked.download_info_url)
        .header(reqwest::header::AUTHORIZATION, format!("OAuth {token}"))
        .send()
        .await
        .expect("GET downloadInfoUrl")
        .text()
        .await
        .expect("read downloadInfoUrl body as text");
    let ticket = DownloadTicket::from_xml(&xml).expect("parse download-info XML");
    let direct_url = ticket.direct_url();

    // 5. HEAD the direct URL, expect 200.
    let head_status = raw_client
        .head(&direct_url)
        .send()
        .await
        .expect("HEAD the direct url")
        .status();
    assert_eq!(
        head_status.as_u16(),
        200,
        "direct url must resolve to 200 OK"
    );

    println!(
        "live smoke ok: likes_sampled={track_count} picked_codec={} picked_kbps={} head_status={}",
        picked.codec,
        picked.bitrate_in_kbps,
        head_status.as_u16()
    );
}
