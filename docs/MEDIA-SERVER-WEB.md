# Jellyfin and Plex web slice: media server commands on the web surface

Marquee Self-Hosted is a separate self-hosted multi-user product for a homelab. It is not a refactor of the Marquee desktop app. This document records the accepted Jellyfin and Plex web slice: all 16 desktop media commands at `marquee/src-tauri/src/lib.rs` lines 118 to 133 are now on the sibling web surface with the exact same names. Handlers live in the new `src-tauri/src/server/media.rs` and dispatch arms live in `src-tauri/src/server/dispatch.rs`.

Code folder: `REPO_PLACEHOLDER`

## The 16 commands

| Command | Web handler purpose |
| --- | --- |
| `media_server_add` | Connect a Jellyfin or Plex server for the caller tenant |
| `jellyfin_quick_connect_start` | Start a Jellyfin Quick Connect sign-in, bound to the starting tenant |
| `jellyfin_quick_connect_poll` | Poll a Quick Connect sign-in started by the same tenant |
| `jellyfin_quick_connect_cancel` | Cancel a Quick Connect sign-in started by the same tenant |
| `plex_pin_start` | Start a Plex PIN sign-in, bound to the starting tenant |
| `plex_pin_complete` | Spend a started Plex PIN once, by its owning tenant only |
| `plex_open_link` | Return the validated fixed Plex sign-in link for the browser to open |
| `media_server_test` | Test the stored credential for a server owned by the caller tenant |
| `media_server_remove` | Delete token and server row for a server owned by the caller tenant |
| `media_server_list` | List media servers owned by the caller tenant |
| `media_server_browse` | Browse a media server owned by the caller tenant |
| `media_playback_plan` | Build a playback plan whose URLs are authenticated same-origin media proxy URLs |
| `media_transcode_stop` | Stop a Jellyfin or Plex transcode session for an owned server |
| `media_progress_set` | Save scoped playback progress and report it to the owned media server |
| `media_playback_open` | Return a validated token-free item page URL for the browser to open |
| `media_server_open` | Return a validated token-free server web page URL for the browser to open |

## Signing in to Jellyfin

Marquee does not try to reproduce a server's login page. A Jellyfin server can use passwords, LDAP, a single sign-on plugin or several at once, and Marquee only needs the access token at the end.

- **Quick Connect is the default.** Connect opens Jellyfin's own Quick Connect page in a new tab with the code filled in. The user signs in there however that server allows, then chooses Authorize. Marquee also shows the code with a link, for a blocked pop-up or a server that lands on its home page after sign-in. It does not depend on a Jellyfin password, which many users of a single sign-on server do not have. Marquee never sees the password.
- **Username and password is the fallback.** When a server has Quick Connect turned off, the form switches to it.
- **API keys are not offered.** A Jellyfin API key has administrator access and no user, so it is the wrong credential for one person's library.

How Marquee identifies itself:

- `DeviceId` is an HMAC under `APP_SECRET_KEY` of the tenant and the server address. Jellyfin keeps one token per user and device id and revokes the old one at each sign-in, so a shared id made two Marquee installs sign each other out.
- The token travels in `Authorization: MediaBrowser ..., Token="..."`, the form Jellyfin documents. `X-Emby-Token` stops working when a server turns `EnableLegacyAuthorization` off.
- Signing in again to a connected account replaces the stored token, because Jellyfin has already revoked it.

Connections made before this change keep working. Jellyfin looks the user up by token, not by device id.

## Adaptation map

Differences are the web edges only. The copied media services, clients and proxy core are reused, and the desktop Tauri path for external opens is unchanged.

- Identity first: subject and tenant come from the verified proxy identity, resolved before any handler runs. No handler reads a tenant, user or subject from the request body.
- Credential storage: credentials are encrypted under `APP_SECRET_KEY` with tenant-namespaced entries `media:{tenant}:{kind}:{server_id}`. Jellyfin Quick Connect is owner-bound. The Plex PIN is spend-once and owner-bound.
- Playback plans use only authenticated same-origin `/media/{server_id}/...` URLs. The media proxy reads the tenant-scoped credential only after scoped ownership succeeds.
- External open: the server returns a validated token-free URL. The frontend opens it only in web mode. The server opens nothing itself.
- Plex native direct variants with `mp4`, `m4v`, `webm` or `mov` containers are adapted to the web decoder. MKV stays native.
- `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` are unchanged. The reviewer confirmed no diff in `proxy.rs` or `pstream_proxy.rs`.

## Security design

- Subject and tenant come from the verified proxy identity, never the body. Strict argument shapes refuse smuggled fields in nested inputs and beside the documented arguments, answering `VALIDATION` (HTTP 400) before handler logic runs.
- Server rows and playback rows are read and written through the scoped database layer with the caller tenant bound in the same statement. A cross-tenant server id answers like an unknown one.
- Credentials stay encrypted under `APP_SECRET_KEY` in tenant-namespaced entries. A credential never reaches a response, a log line or a URL the browser sees.
- Playback plans carry only authenticated same-origin `/media/{server_id}/...` URLs. The plan source page is cleared, and its upstream error URLs are scrubbed, so no upstream web URL rides the envelope.
- Open URLs are validated before they reach the browser: http or https only where allowed, a host is required, userinfo is refused, and token-carrying query and fragment parameters are refused. The stored server web root builds its path from the stored base address only, dropping any query or fragment.
- Jellyfin Quick Connect pendings and Plex PINs are bound to the tenant that started them. Another tenant polling, canceling or completing them gets the same typed refusal as an unknown handle.

## Reviewer fixes applied

Muse Ember reviewed the slice, requested four strictness fixes, rechecked them, and accepted for writeback and local commit with no blocker. The fixes applied were:

- `deny_unknown_fields` on `MediaServerAddInput`, `JellyfinQuickConnectStartInput`, `MediaServerBrowseInput` and `MediaProgressInput` in `domain.rs`.
- `media_server_open` parses `MediaServerIdArgs` via `strict_input`, with the unused `required_string` helper deleted.
- `media_server_list` and `plex_pin_start` run the `EmptyArgs` strict check first, with dispatch passing `&args`.
- A new integration test, `smuggled_tenant_fields_are_refused_as_validation`, covers seven smuggled-field cases, all answering 400 `VALIDATION`.

## Still 501

All still-501 commands remain 501, including `extension_open`, the browser check commands, the fork and CloudStream commands, `player_native_open`, `player_native_command`, `player_source_open`, `stremio_addon_list`, `stremio_addon_plan` and `update_feed_probe`. No weakened check and no disabled feature were introduced to make the slice pass, and the 501 test passed in the reviewer gate.

## Gates and verdict

Gates were re-run by Muse Ember after the fixes. They were not re-run by the writeback worker in its own session, and this document does not claim otherwise.

- `cargo fmt --all -- --check`: exit 0.
- `cargo clippy --all-targets -- -D warnings`: exit 0, no warnings.
- `cargo test`: 647 passed, 0 failed, 3 ignored.
- `pnpm check`: 0 errors and 0 warnings.
- `pnpm build`: OK in 5.66s, with only the pre-existing chunk-size warning.

Dist was restored after the build and the three new hashed assets were deleted. Verdict: accepted for writeback and local commit, with no blocker.

## Residuals, recorded honestly

- No real Jellyfin or Plex server was contacted and no browser click-through was run. All playback, PIN and Quick Connect evidence is loopback mock integration tests plus type and build checks. No real Jellyfin or Plex playback happened in this slice evidence.
- The `window.open` paths are code reviewed but not browser exercised.
- Plex MKV and other native-only containers stay on the native decoder with no web native session. They rely on the player unavailable state and the one-time transcode fallback, and that path is not browser verified.
- A Plex PIN spent before the authorization wait cannot be retried with the same PIN.
- `adapt_native_variants` treats a missing container hint as playable when the plan kind is `Mp4` or `Webm`. Named containers are tested, but real Plex metadata is not.
- Open-URL token scanning covers named query and fragment parameters plus raw name needles, but no exotic live case was exercised.
- The pre-existing `media_items` cache has no tenant column and keys by server id, with no cross-tenant read path in this slice. A future offline-browse slice should tenant-scope it.

## Boundaries kept

- No file in the desktop repository or the desktop vault was changed by this writeback.
- No push, tag, publish or release was made.
- No secret value, personal server URL or email address is in this document.
- No em dash and no emoji were added.
