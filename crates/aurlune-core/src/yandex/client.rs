//! reqwest-based Yandex Music HTTP client (OAuth token, api.music.yandex.net).
//!
//! Auth and UA values are grep-verified against the owner's archived
//! mediasave bots (research.md R1's source):
//! `archive/mediasave/media-save-yandex-music-bot/src/services/yandexMusicService.ts`
//! sends `Authorization: OAuth <token>` plus a desktop browser `User-Agent`
//! so the unofficial API does not reject requests from an unrecognised
//! client. `base_url` is a plain field rather than a hardcoded constant in
//! every request path, so tests can point a client at a local mock server
//! instead of the real API.

use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode};
use serde::de::DeserializeOwned;
use tokio::time::sleep;

/// `https://api.music.yandex.net`, per research.md R1.
pub const DEFAULT_BASE_URL: &str = "https://api.music.yandex.net";

/// Grep-verified against the owner's archived mediasave bots (see module
/// doc): the unofficial API accepts a plain desktop browser UA.
const DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

/// research.md R1: "honour 429 by pausing 60 s" -- exactly one such pause
/// per request, never a retry loop.
const RATE_LIMIT_SLEEP: Duration = Duration::from_secs(60);

/// research.md R1: "exponential backoff 1/2/4 s" on transport errors and
/// 5xx responses.
const RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Everything that can go wrong building the client or talking to the
/// Yandex Music API.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// `reqwest::ClientBuilder::build` failed (e.g. TLS backend init).
    #[error("failed to build the Yandex Music HTTP client: {0}")]
    Build(#[source] reqwest::Error),
    /// The OAuth token contains bytes that are not a valid HTTP header
    /// value (e.g. an embedded newline).
    #[error("token is not a valid HTTP header value")]
    InvalidToken,
    /// The request never got a response: exhausted the retry ladder on
    /// connect/timeout/transport failures.
    #[error("request to {url} failed after retries: {source}")]
    Transport {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    /// The server kept answering with a non-success status after
    /// exhausting the retry ladder (or a 429 survived the single 60 s
    /// pause).
    #[error("{url} returned {status} after retries")]
    Status { url: String, status: StatusCode },
    /// The response body was not valid JSON, or not the expected shape.
    #[error("failed to decode JSON body from {url}: {source}")]
    Decode {
        url: String,
        #[source]
        source: reqwest::Error,
    },
}

/// Thin wrapper around `reqwest::Client` scoped to the Yandex Music API:
/// owns the OAuth header, the desktop UA, the base URL (injectable for
/// tests) and the retry/rate-limit policy from research.md R1.
#[derive(Debug, Clone)]
pub struct YandexClient {
    http: reqwest::Client,
    base_url: String,
    retry_backoffs: &'static [Duration],
    rate_limit_sleep: Duration,
}

impl YandexClient {
    /// A client talking to the real API at [`DEFAULT_BASE_URL`].
    pub fn new(token: &str) -> Result<Self, ClientError> {
        Self::with_base_url(token, DEFAULT_BASE_URL)
    }

    /// Same as [`Self::new`] but pointed at an arbitrary base URL, so
    /// tests can run it against a local mock server instead of the real
    /// Yandex Music API.
    pub fn with_base_url(token: &str, base_url: impl Into<String>) -> Result<Self, ClientError> {
        let mut auth_value = HeaderValue::from_str(&format!("OAuth {token}"))
            .map_err(|_| ClientError::InvalidToken)?;
        auth_value.set_sensitive(true);

        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth_value);
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent(DESKTOP_USER_AGENT)
            .build()
            .map_err(ClientError::Build)?;

        Ok(Self {
            http,
            base_url: base_url.into(),
            retry_backoffs: &RETRY_BACKOFFS,
            rate_limit_sleep: RATE_LIMIT_SLEEP,
        })
    }

    /// Test-only seam: same as [`Self::with_base_url`] but with a caller-
    /// supplied retry policy, so retry/rate-limit behaviour can be proven
    /// with millisecond durations instead of the real 1/2/4/60 s.
    #[cfg(test)]
    fn with_retry_policy(
        token: &str,
        base_url: impl Into<String>,
        retry_backoffs: &'static [Duration],
        rate_limit_sleep: Duration,
    ) -> Result<Self, ClientError> {
        let mut client = Self::with_base_url(token, base_url)?;
        client.retry_backoffs = retry_backoffs;
        client.rate_limit_sleep = rate_limit_sleep;
        Ok(client)
    }

    /// `{base_url}{path}`, e.g. `path = "/account/status"`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// GET `path` with the given query pairs, retrying per the policy
    /// above, and decode the body as `T` once a success status comes back.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, ClientError> {
        let url = self.url(path);
        let response = self
            .send_with_retry(&url, || self.http.get(&url).query(query))
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(ClientError::Status { url, status });
        }

        response
            .json::<T>()
            .await
            .map_err(|source| ClientError::Decode { url, source })
    }

    /// `POST path` with a form-urlencoded `body`, retrying per the same
    /// policy as [`Self::get_json`]. `yandex::likes`'s `like`/`unlike`
    /// calls use this for research.md R1's `track-ids=id:albumId` shape;
    /// unlike `get_json` there is no response body to decode, only the
    /// status matters. (Added folding `yandex::likes`'s previously
    /// private HTTP client onto this one -- see that module's doc.)
    pub async fn post_form(&self, path: &str, body: String) -> Result<(), ClientError> {
        let url = self.url(path);
        let response = self
            .send_with_retry(&url, || {
                self.http
                    .post(&url)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body.clone())
            })
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(ClientError::Status { url, status });
        }
        Ok(())
    }

    /// Run `build` (constructing a fresh request each attempt, since a
    /// `RequestBuilder` is consumed by `send`), honouring the 429/backoff
    /// policy, and return the final response -- success or not -- once no
    /// retry is left to try.
    async fn send_with_retry<F>(&self, url: &str, mut build: F) -> Result<Response, ClientError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let mut attempt = 0usize;
        let mut rate_limited_once = false;

        loop {
            match build().send().await {
                Ok(response) => {
                    let status = response.status();

                    if status == StatusCode::TOO_MANY_REQUESTS && !rate_limited_once {
                        rate_limited_once = true;
                        sleep(self.rate_limit_sleep).await;
                        continue;
                    }

                    if status.is_server_error() && attempt < self.retry_backoffs.len() {
                        sleep(self.retry_backoffs[attempt]).await;
                        attempt += 1;
                        continue;
                    }

                    return Ok(response);
                }
                Err(source) => {
                    let transport_error =
                        source.is_connect() || source.is_timeout() || source.is_request();
                    if transport_error && attempt < self.retry_backoffs.len() {
                        sleep(self.retry_backoffs[attempt]).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(ClientError::Transport {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde::Deserialize;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Pong {
        ok: bool,
    }

    const FAST_BACKOFFS: [Duration; 3] = [
        Duration::from_millis(1),
        Duration::from_millis(2),
        Duration::from_millis(4),
    ];

    #[tokio::test]
    async fn get_json_sends_oauth_header_and_desktop_user_agent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ping"))
            .and(header("Authorization", "OAuth test-token"))
            .and(header("User-Agent", DESKTOP_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;

        let client = YandexClient::with_base_url("test-token", server.uri()).expect("build client");
        let pong: Pong = client.get_json("/ping", &[]).await.expect("get_json");
        assert_eq!(pong, Pong { ok: true });
    }

    #[tokio::test]
    async fn get_json_passes_query_pairs_through() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("text", "noize mc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;

        let client = YandexClient::with_base_url("t", server.uri()).expect("build client");
        let pong: Pong = client
            .get_json("/search", &[("text", "noize mc")])
            .await
            .expect("get_json with query");
        assert_eq!(pong, Pong { ok: true });
    }

    #[tokio::test]
    async fn a_single_429_is_slept_through_then_the_retry_succeeds() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_responder = Arc::clone(&calls);

        Mock::given(method("GET"))
            .and(path("/rate-limited"))
            .respond_with(move |_req: &Request| {
                let seen = calls_in_responder.fetch_add(1, Ordering::SeqCst);
                if seen == 0 {
                    ResponseTemplate::new(429)
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true}))
                }
            })
            .expect(2)
            .mount(&server)
            .await;

        let client = YandexClient::with_retry_policy(
            "t",
            server.uri(),
            &FAST_BACKOFFS,
            Duration::from_millis(5),
        )
        .expect("build client");

        let pong: Pong = client
            .get_json("/rate-limited", &[])
            .await
            .expect("get_json after one 429");
        assert_eq!(pong, Pong { ok: true });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "exactly one retry after 429"
        );
    }

    #[tokio::test]
    async fn a_second_429_after_the_single_pause_is_returned_as_status_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/always-limited"))
            .respond_with(ResponseTemplate::new(429))
            .expect(2)
            .mount(&server)
            .await;

        let client = YandexClient::with_retry_policy(
            "t",
            server.uri(),
            &FAST_BACKOFFS,
            Duration::from_millis(5),
        )
        .expect("build client");

        let err = client
            .get_json::<Pong>("/always-limited", &[])
            .await
            .expect_err("still 429 after the one pause");
        match err {
            ClientError::Status { status, .. } => {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS)
            }
            other => panic!("expected Status(429), got {other}"),
        }
    }

    #[tokio::test]
    async fn a_5xx_is_retried_along_the_backoff_ladder_then_succeeds() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_responder = Arc::clone(&calls);

        Mock::given(method("GET"))
            .and(path("/flaky"))
            .respond_with(move |_req: &Request| {
                let seen = calls_in_responder.fetch_add(1, Ordering::SeqCst);
                if seen < 2 {
                    ResponseTemplate::new(503)
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true}))
                }
            })
            .expect(3)
            .mount(&server)
            .await;

        let client = YandexClient::with_retry_policy(
            "t",
            server.uri(),
            &FAST_BACKOFFS,
            Duration::from_secs(60),
        )
        .expect("build client");

        let pong: Pong = client
            .get_json("/flaky", &[])
            .await
            .expect("get_json after two 5xx retries");
        assert_eq!(pong, Pong { ok: true });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_5xx_that_never_recovers_exhausts_the_ladder_and_returns_status_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/always-down"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1 + FAST_BACKOFFS.len() as u64)
            .mount(&server)
            .await;

        let client = YandexClient::with_retry_policy(
            "t",
            server.uri(),
            &FAST_BACKOFFS,
            Duration::from_secs(60),
        )
        .expect("build client");

        let err = client
            .get_json::<Pong>("/always-down", &[])
            .await
            .expect_err("permanently down must fail after the ladder");
        match err {
            ClientError::Status { status, .. } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR)
            }
            other => panic!("expected Status(500), got {other}"),
        }
    }

    #[tokio::test]
    async fn a_4xx_other_than_429_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/not-found"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let client = YandexClient::with_retry_policy(
            "t",
            server.uri(),
            &FAST_BACKOFFS,
            Duration::from_secs(60),
        )
        .expect("build client");

        let err = client
            .get_json::<Pong>("/not-found", &[])
            .await
            .expect_err("404 must surface immediately");
        match err {
            ClientError::Status { status, .. } => assert_eq!(status, StatusCode::NOT_FOUND),
            other => panic!("expected Status(404), got {other}"),
        }
    }

    #[test]
    fn with_base_url_rejects_a_token_that_is_not_a_valid_header_value() {
        let err = YandexClient::with_base_url("bad\ntoken", DEFAULT_BASE_URL)
            .expect_err("newline in token must be rejected");
        assert!(matches!(err, ClientError::InvalidToken));
    }
}
