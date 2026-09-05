//! Proof for T015: `yandex::likes` against a `wiremock` server serving the
//! recorded fixtures, asserting the `/tracks` batching contract (2 calls for
//! 51 ids: 50 then 1).

use aurlune_core::yandex::likes::{self, LikesHttp, ShortTrack};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT_STATUS_FIXTURE: &str = include_str!("fixtures/account_status.json");
const LIKES_TRACKS_FIXTURE: &str = include_str!("fixtures/likes_tracks.json");
const TRACKS_BATCH_FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

async fn http_against(server: &MockServer) -> LikesHttp {
    LikesHttp::new(server.uri(), "y0_test-token")
}

#[tokio::test]
async fn account_uid_reads_the_fixture_uid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(ACCOUNT_STATUS_FIXTURE, "application/json"),
        )
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let uid = likes::account_uid(&http)
        .await
        .expect("account_uid should parse the fixture");

    assert_eq!(uid, 123_456_789);
}

#[tokio::test]
async fn liked_short_reads_the_three_fixture_tracks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/123456789/likes/tracks"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(LIKES_TRACKS_FIXTURE, "application/json"),
        )
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let tracks = likes::liked_short(&http, 123_456_789)
        .await
        .expect("liked_short should parse the fixture");

    assert_eq!(tracks.len(), 3);
    assert_eq!(
        tracks[0],
        ShortTrack {
            id: 108_088_677,
            album_id: 25_628_771
        }
    );
    assert_eq!(
        tracks[2],
        ShortTrack {
            id: 147_905_229,
            album_id: 40_526_405
        }
    );
}

#[tokio::test]
async fn tracks_full_batches_51_ids_into_two_calls() {
    let server = MockServer::start().await;
    let guard = Mock::given(method("GET"))
        .and(path("/tracks"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(TRACKS_BATCH_FIXTURE, "application/json"),
        )
        .mount_as_scoped(&server)
        .await;

    let ids: Vec<ShortTrack> = (1..=51)
        .map(|n| ShortTrack {
            id: n,
            album_id: n * 10,
        })
        .collect();

    let http = http_against(&server).await;
    let tracks = likes::tracks_full(&http, &ids)
        .await
        .expect("tracks_full should succeed against the mock");

    // 2 batches were fetched (50 + 1); each call's response is the same
    // 3-track fixture, so 6 tracks came back in total.
    assert_eq!(tracks.len(), 6);

    let received = guard.received_requests().await;
    assert_eq!(received.len(), 2, "51 ids must fetch in exactly 2 calls");

    let ids_per_call: Vec<usize> = received
        .iter()
        .map(|request| {
            let (_, value) = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "track-ids")
                .expect("each /tracks call must carry track-ids");
            value.split(',').count()
        })
        .collect();

    assert_eq!(ids_per_call, vec![50, 1], "batches must be 50 then 1");
}
