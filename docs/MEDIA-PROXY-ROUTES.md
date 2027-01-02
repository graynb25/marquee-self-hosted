# Media proxy routes: authenticated same-origin streaming

Marquee Self-Hosted is a separate self-hosted multi-user product for a homelab. It is not a refactor of the Marquee desktop app. This document records slice 12: media streaming through the main server instead of through loopback proxy listeners copied from the desktop core.

Code folder: `REPO_PLACEHOLDER`

Sources: `src-tauri/src/server/media_proxy.rs` (new route handler and tests), `src-tauri/src/server/mod.rs` (route registration), `src-tauri/src/proxy.rs` (copied forwarding core, session registry), `src-tauri/src/ext/pstream_proxy.rs` (extension stream proxy gate), `src-tauri/src/db/scoped.rs` (scoped media server lookup), `src-tauri/src/state.rs` (server app state construction).

## The problem this slice removes

The copied desktop proxy trusts the caller. Each media server session binds `127.0.0.1` on an ephemeral port, puts a random path token in the URL, and forwards GET and HEAD requests to that server after injecting the media server token header in Rust. Anyone who can connect to that loopback port and knows the token URL can stream. That trust shape cannot survive here. One front proxy signs the user in, every request to the main server must carry its proof, and a user must never reach another tenant's media server. A loopback listener beside the main server would be a second door with a different lock.

## New routes

Registered on the main axum server in `src-tauri/src/server/mod.rs`, inside the existing front proxy proof middleware layer, with no new listener and no published port:

| Route | Methods | Meaning |
| --- | --- | --- |
| `/media/{server_id}/{*rest}` | GET, HEAD | Forward one media path (`{rest}`) to the named media server. |
| `/media/{server_id}` | GET, HEAD | No media path follows the server id. Answers not found. |
| `/media` | GET, HEAD | No server id. Answers not found. |

`{server_id}` is the row id in the `media_servers` table. `{rest}` is the upstream path relative to that server's configured base URL, for example a Jellyfin `Videos/...` stream path, an `Items/.../Images/...` artwork path, a Plex `/library/...` part path, a transcode playlist or segment path, or a subtitle path. The already percent-encoded rest shape is passed to the forwarding core unchanged, so its escape checks see exactly what the browser sent.

Only GET and HEAD are proxied. Every other method answers 405 before any database work. There is no OPTIONS preflight on this route: a same-origin browser request does not preflight, and the desktop loopback CORS preflight stays with the loopback listener it belongs to.

Playback plan URL builders in the copied services take a proxy base string. In the sibling server, `ProxyManager::ensure` in same-origin mode returns `/media/{server_id}` as that base, so plan, variant, subtitle and poster URLs built from it are same-origin paths the browser can load directly. The frontend already rewrites loopback plan URLs to same-origin paths in web mode and leaves relative paths untouched. No frontend source changed in this slice.

## Authorization path, in order

Every media request runs these steps in this order. A step that fails stops the request; no later step runs.

1. **Front proxy proof.** The existing `require_front_proxy` middleware wraps the whole router, media routes included. A missing or wrong `x-marquee-proxy-proof` header, an unconfigured shared secret, or a missing, blank or overlong `Remote-User` subject answers 401 with the structured unauthorized error. This check is unchanged.
2. **Method.** Anything other than GET or HEAD answers 405.
3. **Subject to tenant.** The verified subject resolves through `db::scoped::resolve_or_claim`, the same entry point command dispatch uses. A blank subject or the reserved maintenance subject is refused there as unauthorized. No header, query value or body field can pick a tenant.
4. **Server ownership.** The new `db::scoped::media_server` lookup binds the resolved tenant id and the requested server id in one statement (`WHERE tenant_id = ?1 AND id = ?2`). No row answers 404 with the plain text `That media server was not found.` Cross-tenant, unknown and malformed media paths all answer the same 404, never 403, so a subject cannot tell whether another tenant's server exists. The upstream server is never contacted for a failed lookup.
5. **Token query refusal.** A query naming `x-plex-token`, `x-emby-token`, `api_key`, `token` or `access_token` answers 400. The only way a credential travels upstream is the header the forwarding core injects.
6. **Credential read.** Only after ownership succeeds does the handler read the media server token with `keyring::read_media_server_token`, the `APP_SECRET_KEY` encrypted secret store keyed by kind and server id. A missing or unreadable credential fails closed as the same 404. Server ids are globally unique in the schema (`UNIQUE (id)` on `media_servers`), so the store key cannot collide across tenants, and the scoped row check runs first in any case.
7. **Session and forwarding.** The handler ensures the server's session in the same-origin registry (`ProxyManager::ensure_state`) using the stored base URL, kind and just-read token, then hands the request to the copied forwarding core described below. Active playback state lives in that session: a registered Jellyfin transcode scope restricts `Videos/` paths to its item and its PlaySessionIds, and a registered Plex transcode session restricts transcode paths to that session. Those checks are the copied core's, unchanged.

The stored base URL and the upstream token are never logged by the new handler, never placed in a response header, and never written into a rewritten playlist URL. Response headers come from the copied allowlist (`content-type`, `content-length`, `content-range`, `content-encoding`, `accept-ranges`, `cache-control`, `etag`, `last-modified`, `content-disposition`), which has no credential header in it.

## What was reused from the copied proxy

The forwarding logic in `src-tauri/src/proxy.rs` was not rewritten. It was split at its existing seam:

- `handle_proxy` keeps the loopback-only entry checks (host must be loopback, OPTIONS preflight, method, constant-time path token) and then delegates.
- The new `forward_media_request` holds everything after path extraction, verbatim: token query refusal, Jellyfin item and session scope checks, Plex and Jellyfin transcode kind checks, per-kind path allowlists, `build_upstream` same-origin confinement, two per-session concurrency pools (one for images, one for everything else), `send_upstream` token header injection with Range and If-Range forwarding (suppressed on playlists), redirect following confined to the server origin with re-allowlisting, and the body caps (32 MB images, 128 GB stream runaway guard, 4 MB playlists, 2 MB subtitles).
- Concurrency is capped per media server session by two separate pools of 8 permits each, for up to 16 upstream requests per session. Non-image requests take a non-image permit or fail at once with HTTP 503 and the plain text `The proxy is busy.` Image requests, which cover Jellyfin artwork and Plex posters, backdrops and thumbnails, wait up to 15 seconds for one of the 8 image permits and then get the same HTTP 503 `The proxy is busy.` A busy image pool never blocks playback, and an image waiting for a turn does not hold a non-image permit.
- `forward_response`, `forward_subtitle` (SRT to WebVTT conversion included) and `forward_playlist` are the same functions. `forward_playlist` gained one parameter, the caller-chosen proxy base, replacing its internal loopback base, so rewritten playlist children use `/media/{server_id}` on the server route and the loopback base on the desktop listener. Relative playlist children stay relative and resolve against the playlist URL on the same origin.
- Transcode registration (`register_plex_transcode`, `register_jellyfin_transcodes`, `clear_plex_transcode`, `jellyfin_transcode_has_session`) operates on the same session state in both modes, so a future playback command registers scope exactly as the desktop command does.

## What was removed or gated

Exactly this, and no more:

- **Media proxy loopback sessions are gated off in the sibling server.** `ProxyManager` gained a same-origin mode (`ProxyManager::same_origin()`). `AppState::new` now builds that mode, so `ensure` registers forwarding state with public base `/media/{server_id}` and binds no listener, holds no port and spawns no serve task. `ProxyManager::new()` keeps the desktop loopback behaviour unchanged for the copied core and its tests. In the sibling server process there is no media loopback port to reach.
- **The extension stream proxy loopback listener is gated off in the sibling server.** `PstreamProxy::without_loopback_listener()` is what `AppState::new` builds. Its `start` fails closed with a media playback proxy error, so `ensure_base` and `proxy_url_for` return an error instead of binding `127.0.0.1`. Probes that need the proxy answer unknown, which the probe code already treats as unproven rather than dead. `PstreamProxy::new()` keeps desktop behaviour. There is no same-origin extension stream route in this slice; extension commands are still not implemented on the web surface, and a future slice must add an authenticated route rather than re-enabling this listener.
- Nothing else was removed. The loopback handlers, host checks, path tokens and all copied proxy tests stay and keep passing in loopback mode.

## Tests

New tests in `src-tauri/src/server/media_proxy.rs`, each driving the real router (proof middleware included) against an in-memory database and a local mock Jellyfin upstream:

- `media_without_proof_is_unauthorized`: no proof header answers 401, upstream untouched.
- `media_with_wrong_proof_is_unauthorized`: a wrong proof value answers 401.
- `media_without_a_subject_is_unauthorized`: valid proof with no Remote-User subject answers 401.
- `cross_tenant_server_access_answers_not_found`: Bob's valid request for Alice's server answers 404 and the upstream receives nothing. An unknown server id answers the same 404 for Alice.
- `media_server_without_a_credential_answers_not_found`: Alice's own server with no stored credential answers 404, upstream untouched.
- `token_query_names_are_rejected`: `token`, `api_key` and `X-Plex-Token` query names each answer 400, upstream untouched.
- `only_get_and_head_are_proxied`: POST, PUT and DELETE answer 405; HEAD answers 200 with the image content type and an empty body.
- `upstream_token_is_sent_upstream_and_never_echoed`: a successful GET returns the image bytes; the test token appears in no response header and not in the body, the upstream received it only in the `x-emby-token` header, and the upstream path carries no token.

One new test in `src-tauri/src/proxy.rs`:

- `same_origin_manager_registers_without_a_listener`: the same-origin manager reports loopback disabled, `ensure` returns `/media/{server_id}` with no credential in it, a session state exists, and a second `ensure` reuses the same base.

The media test helper also asserts at construction that the sibling `AppState` proxy binds no loopback listener.

## Verification actually run

Run from `REPO_PLACEHOLDER\src-tauri` in this session on 2026-12-10:

```
cargo test
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
```

The first clippy run caught one lint in the new handler (a comparison to an empty slice). It was fixed to the clearer form and all three commands were run again after that last code change. Final results:

- `cargo test`: exit code 0. 529 tests run: 527 passed, 0 failed, 2 ignored (the two pre-existing live-service smoke tests that need environment credentials). Binary tests 0, doc tests 0.
- `cargo fmt --all -- --check`: exit code 0.
- `cargo clippy --all-targets -- -D warnings`: exit code 0.

Not verified in this session: a browser click-through against a running server with a real media server, and live Jellyfin or Plex streaming end to end. The new route tests use tower `oneshot` against the router and a loopback mock upstream. The copied loopback proxy tests (range forwarding, transcode playlists, subtitle conversion, redirect confinement) cover the shared forwarding core in its desktop entry point, and the same core serves the new route. No server process was left running by this session.

## What remains

- The playback commands themselves (`media_playback_plan`, transcode stop, progress reporting, media server management) are still not implemented on the web surface and still answer the structured NOT_IMPLEMENTED error with HTTP 501. This slice adds the routes those commands will build URLs for; it adds no command coverage.
- No same-origin route exists yet for extension (pstream) streams. The extension stream proxy listener stays gated off in the sibling server until a slice adds an authenticated route for it.
- Progress and playback state writes for media items (`media_playback` rows) stay with the future media commands. The route gate is server ownership through `db::scoped` plus the copied active transcode scope checks; it does not require a stored playback row, so first-play direct streams and artwork browsing on an owned server work as they do on the desktop.
- OIDC, mTLS, container changes and frontend changes are out of scope and untouched.

## Boundaries kept

- No frontend source change, no container change, no additional command coverage, no mTLS, no OIDC, no release, no tag and no `marquee-releases` change.
- No new listener and no published port. The app port publishing decision is unchanged.
- No file in the desktop repository was changed.
- No push was made.
- No secret value, credential or personal server URL is in this document.
- No em dash and no emoji were added.
