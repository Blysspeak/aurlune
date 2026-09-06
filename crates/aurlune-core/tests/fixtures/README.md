# Yandex Music API fixtures

Captured 2026-09-05 against the real API at `https://api.music.yandex.net`,
using the owner's token at `~/.config/ym/token` (`Authorization: OAuth <token>`,
desktop `User-Agent`, per `research.md` R1). All requests were read-only GET;
nothing was liked, unliked, or otherwise mutated.

## Endpoints per file

| file | endpoint | notes |
|---|---|---|
| `account_status.json` | `GET /account/status` | live capture, then redacted and trimmed |
| `likes_tracks.json` | `GET /users/{uid}/likes/tracks` | live capture, trimmed to 3 of the account's real liked entries |
| `tracks_batch.json` | `GET /tracks?track-ids=id:albumId,...` (batch of 3) | live capture, verbatim `result` array, no PII present in track/album/artist objects |
| `download_info.json` | `GET /tracks/{id}:{albumId}/download-info` | see "aac codec" note below — partially synthetic |
| `download_info.xml` | the `downloadInfoUrl` from one `download_info.json` entry | live capture, verbatim |
| `search.json` | `GET /search?text=noize+mc&type=track&page=0&page-size=5` | live capture, trimmed to 1 result |

`invocationInfo` (internal Yandex hostnames / req-id, not consumed by any
client code) was stripped from every fixture to keep them small.

## Track selection (tracks_batch.json / likes_tracks.json)

Three real liked tracks, chosen to cover the FR-013 language cases named in
the task:

- `108088677` "Adeleine" (artist "Champs", album genre `alternative`) — fully Latin, no rus* signal.
- `153992687` "MI LOVE" (artists "Эндшпиль", "TumaniYO", album genre `rusrap`) — Latin title, rus* genre family, Cyrillic artist name.
- `147905229` "драма" (artist "UNIK", album genre `rap`) — Cyrillic title, non-rus* genre.

## Redaction rules applied

- `account.uid` and `library.uid` replaced with `123456789` everywhere.
- `account.login`, `defaultEmail`, `fullName`, `firstName`, `secondName`,
  `displayName`, `birthday` removed entirely from `account_status.json`
  (none of this is consumed by any planned client code; only `result.account.uid`
  is per R1).
- `library.playlistUuid` replaced with a zeroed placeholder UUID (a persistent
  per-account identifier, treated like a token).
- Track/album/artist objects (`tracks_batch.json`, `search.json`) carry no
  account PII in the first place (public catalogue metadata: artist ids, cover
  URIs, disclaimer codes) and were kept verbatim.
- Nothing resembling the OAuth token itself appears in any fixture.

## aac codec: could not be captured live (deviation from the task line)

`research.md` R1 and this task's description expect `download_info.json` to
carry aac 192/128 entries. Live probing on 2026-09-05 (5 different liked
tracks, plus a `?hq=1&external-domain=music.yandex.ru&overembed=no` query
variant) against `GET /tracks/{id}:{albumId}/download-info` only ever
returned `codec: "mp3"` at 192 and 320 kbps for this account/token — never
`aac`. A web search confirms aac/flac/he-aac selection now lives behind a
different, HMAC-signed endpoint (`GET /get-file-info?...&codecs=flac,aac,he-aac,mp3&sign=...`)
whose signing secret is not derivable from this token; that endpoint is out of
scope for this fixture capture.

`download_info.json` therefore contains:
- two **real, live-captured** `mp3` entries (192 and 320 kbps, for track
  `108088677`) — downloadInfoUrl kept verbatim (the embedded `sign`/`ts` are
  short-lived and already expired).
- two **synthetic** `aac` entries (192 and 128 kbps), shaped identically to
  the real ones but with an obviously-placeholder `downloadInfoUrl`
  (`sign=00000...`), added so `pick_quality`'s aac branch has fixture
  coverage. These are clearly not live data.

A later task that needs a live-verified aac fixture must either find an
account/track where the legacy endpoint still returns aac, or implement the
signed `get-file-info` endpoint.

## download_info.xml sign verification

The XML in this fixture was round-tripped through the R1 formula
(`sign = md5("XGRlBW9FXlekgbPrRHuSiA" + path[1..] + s)`, direct URL
`https://{host}/get-mp3/{sign}/{ts}{path}`) and a `curl -I` against the
resulting URL returned `200 OK`, `Content-Type: audio/mpeg` — the algorithm in
R1 is confirmed correct against the real service.
