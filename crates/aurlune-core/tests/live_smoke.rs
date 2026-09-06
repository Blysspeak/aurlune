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
//! there. Also proves the like/unlike endpoints (research.md R1's open
//! item, T033): they are not in the archived mediasave bots and must be
//! seen working against the real API before `yandex::likes` grows an
//! offline/pending code path around them.

#![cfg(feature = "live")]

use std::path::Path;

use aurlune_core::yandex::client::YandexClient;
use aurlune_core::yandex::download::{DownloadInfo, DownloadTicket, Quality, pick_quality};
use aurlune_core::yandex::models::{AccountStatusResponse, DownloadInfoResponse, LikesResponse};
use serde_json::Value;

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

/// research.md R1's open item: `POST /users/{uid}/likes/tracks/add-multiple`
/// and `.../remove` are not in the archived mediasave bots, so they must be
/// proven against the real API before `yandex::likes::like`/`unlike`
/// (T033) grow an offline/pending path around them.
///
/// Picks a track from `/search` that is not already in the owner's likes,
/// likes it, confirms it now appears in `/users/{uid}/likes/tracks`,
/// unlikes it, and confirms it is gone again. The unlike call always runs
/// immediately after the like-verification read, regardless of what that
/// verification found, so the real account ends up exactly as it started
/// as long as both POSTs reach Yandex -- "net effect on the account must
/// be zero" from this task's description.
#[tokio::test]
#[ignore = "hits the real Yandex Music API with the owner's token; run explicitly"]
async fn live_like_unlike_round_trip_has_zero_net_effect() {
    let token = read_token();
    let client = YandexClient::new(&token).expect("build YandexClient from the real token");
    let raw_client = reqwest::Client::new();

    let account: AccountStatusResponse = client
        .get_json("/account/status", &[])
        .await
        .expect("GET /account/status");
    let uid = account.result.account.uid;

    let liked_before = fetch_liked_ids(&client, uid).await;

    // Fetched as a raw `serde_json::Value` rather than the shared
    // `yandex::models::SearchResponse`/`FullTrack`: the real `/search`
    // response has been observed to repeat the `albums` key twice inside
    // one track object, which `serde`'s derived struct visitor rejects
    // outright ("duplicate field `albums`") even though the batched
    // `/tracks` and `/account/status` shapes above deserialise fine.
    // `serde_json::Value`'s map naturally keeps the last occurrence
    // instead of erroring, which is all this test needs (id + one album
    // id) and sidesteps patching the shared model for one live-test call.
    let search: Value = client
        .get_json(
            "/search",
            &[
                ("text", "kaleo"),
                ("type", "track"),
                ("page", "0"),
                ("page-size", "20"),
            ],
        )
        .await
        .expect("GET /search");
    let results = search["result"]["tracks"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let candidate = results
        .iter()
        .find(|track| {
            track["id"]
                .as_i64()
                .is_some_and(|id| !liked_before.contains(&id))
        })
        .expect("search must return at least one track not already liked");
    let track_id = candidate["id"]
        .as_i64()
        .expect("search result track must have an integer id");
    let album_id = candidate["albums"]
        .as_array()
        .and_then(|albums| albums.first())
        .and_then(|album| album["id"].as_i64())
        .unwrap_or(0);

    let like_status = post_like_action(
        &raw_client,
        &client,
        &token,
        uid,
        "add-multiple",
        track_id,
        album_id,
    )
    .await;
    assert!(
        like_status.is_success(),
        "like request must succeed, got {like_status}"
    );

    let after_like = fetch_liked_ids(&client, uid).await;
    let now_present = after_like.contains(&track_id);

    // Unlike unconditionally, right after the verification read above, so
    // the account is restored regardless of what `now_present` turned out
    // to be -- this is what keeps the net effect zero even if an
    // assertion below fails.
    let unlike_status = post_like_action(
        &raw_client,
        &client,
        &token,
        uid,
        "remove",
        track_id,
        album_id,
    )
    .await;

    let after_unlike = fetch_liked_ids(&client, uid).await;
    let still_present = after_unlike.contains(&track_id);

    assert!(
        unlike_status.is_success(),
        "unlike request must succeed, got {unlike_status}"
    );
    assert!(
        now_present,
        "track {track_id} did not appear in likes after the like call"
    );
    assert!(
        !still_present,
        "track {track_id} is still present in likes after the unlike call"
    );

    println!(
        "live like/unlike smoke ok: track_id={track_id} album_id={album_id} like_status={} unlike_status={}",
        like_status.as_u16(),
        unlike_status.as_u16()
    );
}

/// `GET /users/{uid}/likes/tracks`, projected to just the ids -- everything
/// this file's like/unlike round trip needs to check membership.
async fn fetch_liked_ids(client: &YandexClient, uid: i64) -> Vec<i64> {
    let likes_path = format!("/users/{uid}/likes/tracks");
    let likes: LikesResponse = client
        .get_json(&likes_path, &[])
        .await
        .expect("GET /users/{uid}/likes/tracks");
    likes
        .result
        .library
        .tracks
        .into_iter()
        .map(|track| track.id)
        .collect()
}

/// `POST /users/{uid}/likes/tracks/{action}` with form body
/// `track-ids=id:albumId` (research.md R1), via a plain `reqwest::Client`
/// with a manual `OAuth` header -- `YandexClient` only wraps `GET` today
/// (`get_json`), same reason `live_uid_likes_download_info_and_direct_url_head`
/// above uses its own `raw_client` for the download-info XML and HEAD
/// calls.
async fn post_like_action(
    raw_client: &reqwest::Client,
    client: &YandexClient,
    token: &str,
    uid: i64,
    action: &str,
    track_id: i64,
    album_id: i64,
) -> reqwest::StatusCode {
    let url = client.url(&format!("/users/{uid}/likes/tracks/{action}"));
    raw_client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("OAuth {token}"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(format!("track-ids={track_id}:{album_id}"))
        .send()
        .await
        .expect("POST like/unlike")
        .status()
}
