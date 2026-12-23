# Extension packs

Status as of 2026-12-10. This document records which extension files ship with Marquee Self-Hosted and which are only local testing material. The owner corrected an earlier assumption on 2026-12-10: the manually copied packs are for testing all features and are not shipped.

## Shipped files

These are the core embedded extension files copied in slice 7. They are tracked in git and are part of the product:

- `extensions/public-domain/manifest.json`
- `extensions/public-domain/index.js`
- `extensions/public-domain/icon.svg`
- `extensions/public-domain/README.md`
- `extensions/legal-aether-pack.json`
- `extensions/embed-aether-pack.json`
- `extensions/template-source-pack.json`
- `extensions/community-sample.mqx`

The Rust core embeds them at compile time: `src-tauri/src/ext/builtin.rs` embeds the public-domain package, `src-tauri/src/ext/aether.rs` embeds the three pack files, and the community sample test in `src-tauri/src/ext/service.rs` embeds the mqx archive. No product code changed in this slice.

## Local testing-only packs

The following files are present in the sibling `extensions/` folder for local feature testing only. They are not shipped, not staged and not committed, and they stay untracked:

- `aether-source-pack.json`
- `aniflow-pack.json`
- `anikoto-pack.json`
- `build-youplex-pack.ps1`
- `cno-pack.json`
- `hianime-pack.json`
- `vidcore-pack.json`
- `vixsrc-pack.json`
- `youplex-pack.json`
- `youplex-source.js`

The owner copied these into the sibling folder manually. This session copied none of them: all ten were already present when it started, and each one is byte identical to the desktop file of the same name (SHA-256 compared file by file).

## Inventory notes

- Sibling `extensions/` folder: 14 top-level files plus the `public-domain` folder (4 files).
- Desktop `extensions/` folder: the same 14 top-level files plus the `public-domain` folder and an unpacked `community-sample` folder (4 files).
- Every top-level file in the sibling folder is byte identical to the desktop file of the same name.
- The public-domain files are byte identical in both repositories.
- The desktop has an unpacked `community-sample` folder while the sibling has the packaged `community-sample.mqx`. The mqx archive is the shipped tracked form and is byte identical in both repositories, so the unpacked folder was not copied; copying it would duplicate the same extension.

## Validation checks run

All checks were run in this session on 2026-12-10 against the sibling files:

- JSON parse: PowerShell `ConvertFrom-Json` on every `.json` file in `extensions/`. 11 files parsed, 0 failures.
- JavaScript syntax: `node --check extensions/youplex-source.js`. Passed.
- PowerShell syntax: `[System.Management.Automation.Language.Parser]::ParseFile` on `extensions/build-youplex-pack.ps1`. No errors.
- Secret scan of the ten testing-only files: regular expression scan for email addresses, localhost or private network URLs, credential words (api key, secret, password, bearer, authorization, cookie, token, session id, private key) and 40 or more character token-like strings. No hits. A URL host inventory was also reviewed, and all hosts are public service hostnames.
- No live service test was run and no credential was added.

## Deliberately excluded

- The ten testing-only packs are excluded from git, from the shipped set and from any release.
- No file was excluded for a secret concern, because the scan found no secret value, credential, cookie, personal server URL or email address.
- The unpacked `community-sample` folder from the desktop was not copied, as explained in the inventory notes.
- Nothing was removed from the core shipped set.

## Not verified

- The testing-only packs were not run against live services, so their working state is the owner's report, not something this session verified.
- The extension host behavior with the testing-only packs loaded from disk was not exercised in this session.
- No compile or test run was needed or done in this slice, because no Rust, frontend or product code changed.

## Phase 1a: extension_list web API

Status as of 2026-12-10. The owner accepted all five decisions of the extension web API plan (plan `654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) on 2026-12-10, recorded in project knowledge note `6bd7bd29-3085-4655-a7bb-9b4f23129e3e`. Phase 1a was scoped to `extension_list` only: no built-in seeding, no migration, no extension stream route and no new loopback listener. The other four decisions were still planned at Phase 1a acceptance; Phase 1b below records the tenancy and built-in seeding slice that followed.

What changed:

- `extension_list` is the only new dispatch arm in `src-tauri/src/server/dispatch.rs`. Every other extension, fork and CloudStream command still answers the structured `NOT_IMPLEMENTED` error with HTTP 501.
- `db::scoped::extensions_list` and `db::scoped::extension_get` bind only the verified tenant scope. A tenant id or user id in the request body is never read.
- `ext::service::list_scoped` maps rows through `info_from_row` to the safe `ExtensionInfo` DTO, in the same source order the desktop list uses.
- `map_row` and `info_from_row` were widened to `pub(crate)` with unchanged bodies.
- The server-side SELECT reads the real `manifest_json` and `code` only to derive DTO fields such as capabilities, legal kind, description and embed resolver. `ExtensionInfo` has no field for either, and storage values are never selected, so no raw code, raw manifest or storage value reaches the browser.

Seven new tests: four in `src-tauri/src/server/mod.rs` and three in `src-tauri/src/db/scoped.rs`. They prove cross-tenant invisibility, that a body `tenantId` or `userId` is ignored, that a missing or reserved (`maintenance:local`) subject answers 401, that derived fields are present, and that the wire JSON carries no raw code, raw manifest, storage value, token pattern, or `code` or `manifestJson` key.

Verification and limits:

- Reviewer gate on the final diff: `cargo fmt --check` clean, `cargo clippy --all-targets -- -D warnings` clean, `cargo test` 585 passed, 0 failed, 3 ignored, `git diff --check` clean.
- Not verified: no live browser run in this slice, and no per-command live probe of the 501 names beyond the dispatch fallthrough. No real movie was played through an extension in this slice.
- Nothing needs to change on the desktop end.

## Phase 1b: extension tenancy and per-tenant built-ins

Status as of 2026-12-10. This is the next slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). The owner accepted all five decisions; decision 2 is a built-in row per tenant in a new migration. A SubQ worker implemented Phase 1b and Muse Ember reviewed and accepted it with no fix required, for writeback and local commit.

### Migration 0010

- New migration `src-tauri/migrations/0010_extension_tenancy.sql`, registered in `src-tauri/src/db/migrations.rs` as version 10. Migrations 0001 to 0009 were not edited.
- `extensions` is rebuilt with `PRIMARY KEY (tenant_id, id)` and no `UNIQUE (id)`, so two tenants can own the same package id.
- `extension_storage` and `extension_logs` are rebuilt with composite foreign keys to `(tenant_id, id)`, and the log index is tenant-first: `(tenant_id, extension_id, created_at DESC)`.
- A built-in row is seeded per tenant from one canonical copy where the tenant is missing that package id. A tenant that already owns the id keeps its row and its enabled flag.

### Code changes

- `db::extensions` (`install_builtin`, `install_community`, `list`, `get`, `set_enabled`, `remove_community`, `set_last_error`, `record_health`, `storage_get`, `storage_set`, `storage_remove`, `insert_log`, `list_logs`) binds `tenant_id` in the same statement as the row id. Both installs use `ON CONFLICT(tenant_id, id)`.
- `db::scoped` adds tenant-bound wrappers for the extension row, toggle, remove, storage, log, error and health operations. `claim_owner` and `join_member` install the built-ins for the new tenant. `adopt_maintenance_rows` no longer moves `extensions` or `extension_storage`.
- `ext::builtin::install` loops over existing tenants and `install_for_tenant` seeds one tenant. `ext::service` passes `MAINTENANCE_TENANT_ID` because those web routes remain 501. `list_scoped` is unchanged.
- The Phase 1a `extension_list` still works. Every other extension, fork and CloudStream command still answers 501.
- `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` were not touched. No new route or loopback listener was added.

### Gate and verification

- Reviewer gate rerun on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 588 passed, 0 failed, 3 ignored, `git diff --check` exit 0.
- The reviewer also exercised the shipped SQL on real on-disk WAL database files: an upgrade with a disabled source builtin, a builtin source only in tenant 2, and a fresh database. Code and storage values stayed byte identical, foreign keys were clean, and mismatched or duplicate inserts were refused.

### Honest limits

- No production database upgrade through the real server binary.
- No live HTTP or browser run.
- Runtime extension paths still use the maintenance tenant until their commands get web routes.
- Residuals noted by the reviewer, not blockers: orphan storage or log rows whose extension no longer exists are dropped by the migration joins; a newly seeded builtin starts enabled even if the source copy was disabled; `db/library.rs:142` still has a pre-existing unscoped `SELECT id, name FROM extensions` for source labels that is unreachable from the web today and should be threaded with a tenant or removed before anything wires it up.

Nothing needs to change on the desktop end.

## Phase 2a: extension_plan and the same-origin extension stream

Status as of 2026-12-10. This is the Phase 2a slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted. Decision 3 required an authenticated same-origin extension stream route now, with tenant and entry scoping and no loopback listener. Phase 1a is committed at e9b8492 and Phase 1b at 60b6085. A SubQ worker implemented Phase 2a in five Rust files and Muse Ember reviewed and accepted it for writeback and local commit with no fix required.

### Code changes

- `extension_plan` is the only new dispatch arm in `src-tauri/src/server/dispatch.rs` besides `extension_list`. It takes the resolved scope and the verified subject, accepts only an `input` key, deserializes `PstreamPlanInput` with `deny_unknown_fields` and a manifest-shaped extension id, calls `plan_scoped` in SameOrigin mode, then `state.native.prepare_plan`, the same step `player_source` uses.
- The frontend already sends the matching eight fields: `extensionId`, `tmdbId`, `type`, `season`, `episode`, `streamIndex`, `embedIndex` and `startPositionSec`.
- `GET` and `HEAD /extension-stream/{entry_id}` are inside the protected router behind the front proxy proof. The handler resolves the caller's tenant, and the proxy checks the entry's `ProxyOwner` tenant and extension id before forwarding.
- `scoped_url_for` hands the browser only the same-origin route path, and `serve_same_origin` serves one owned entry. The forwarding core was extracted as `forward_entry`, shared with the loopback listener, and playlist children inherit the parent entry owner.
- `proxy_url_for` still fails closed on the server and no loopback listener is bound. `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` were not touched.
- All extension management, verify, progress, import, fork and CloudStream commands remain 501. `seed_verify_hint` is `cfg(test)` only.

### Tests, gate and verification

Eight new tests. The reviewer gate rerun on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 596 passed, 0 failed, 3 ignored, `git diff --check` clean.

The reviewer verified plan boundary rejection, cross-tenant 404, that an Aether plan contains no upstream host, referer or playlist name in the browser JSON, stream route tenant scoping with stored headers sent upstream only, and that no middleware-free door exists.

### Honest limits and residuals

- No browser run and no real movie was played in this slice.
- The native SameOrigin branch has no end-to-end dispatch test. It was verified by code inspection and the pre-existing `prepare_plan` tests.
- Embeds packs, captions over HTTP and series episodes were not covered end to end.
- HEAD on the stream route was not separately asserted.
- The ownerless HTTP fetch was not asserted, although the code and a unit test refuse it.

Two pre-existing desktop-parity exceptions are recorded as residuals, not regressions:

- `sourcePage` still carries the embed or watch page URL when a pack returns embeds. That is deliberate desktop fallback behaviour, and it is not a stream URL or a header.
- Headerless rows with `needs_proxy` false still go direct with the upstream URL in the plan. That is established desktop behaviour.

If strict decision 3 were later read to include `sourcePage`, a sibling-only fix would empty it in `plan_in` under SameOrigin with an embeds pack test. The review did not make that a blocker.

One small accepted change was not called out in the slice report: `peek_fetch` now reads the entry URL and stored headers directly instead of through the loopback, with redirect none and the 16-hex id check retained. One ordering nuance: on the loopback door, a token query with an unknown id now answers 404 instead of 400, which is not a weakening.

Nothing needs to change on the desktop end.

## Phase 3a: extension management and bounded upload

Status as of 2026-12-11. This is the Phase 3a slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted. Decision 1 is owner-only install, remove and imports, while members list, toggle and play. Decision 4 is a bounded upload plus a validated https URL import with no browser filesystem path. Phase 1a is committed at e9b8492, Phase 1b at 60b6085 and Phase 2a at dc69056. A SubQ worker implemented Phase 3a in five Rust files and Muse Ember reviewed and accepted it for writeback and local commit with no fix required.

### Code changes

- Six new dispatch arms in `src-tauri/src/server/dispatch.rs`: `extension_inspect`, `extension_install`, `extension_remove`, `extension_toggle`, `extension_health` and `extension_logs`. Every other extension, verify, progress, import, fork and CloudStream command still answers the structured `NOT_IMPLEMENTED` error with HTTP 501.
- `extension_install` and `extension_remove` are owner-only. The role is read from `users.role` for the resolved scope user id, never from a header or request body. Remove takes no subject argument because identity and role are resolved before dispatch. Members may toggle, read health and read logs.
- Pending packages are keyed by `(subject, token)` with a five minute TTL and a per-subject cap of 8. A token presented by another subject is refused and is not consumed, so its owner can still use it.
- A bounded raw upload route `POST /api/extensions/upload/{kind}` accepts raw bytes only, with a 4 MB cap for `.mqx` and a 5 MB cap for an Aether pack shape. The JSON invoke body is limited to 1 MB. An Aether body under the cap still answers 501 because the import action is not in this slice.
- `extension_inspect` accepts only base64 `data` with `deny_unknown_fields`, so a `path` field is refused. It parses the bytes through the in-memory package reader without running package code.
- Install, get, set_enabled, remove, storage and logs go through the Phase 1b tenant scoped db layer. Consent is kept and a missing consent answers `EXT_CONSENT_REQUIRED`. A built-in id cannot be installed, trust is assigned by the server, a same-id install reports the update diff, and logs stay redacted.
- The same-origin extension stream route and native playback were not changed. No loopback listener was added, and `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` were not touched.

### Gate and verification

Reviewer gate on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 606 passed, 0 failed, 3 ignored, `git diff --check` clean.

This writeback session re-ran `cargo fmt --all -- --check` (exit 0), `cargo clippy --all-targets -- -D warnings` (exit 0), `cargo test` (606 passed, 0 failed, 3 ignored) and `git diff --check` (clean) on the same working tree.

### Honest limits and residuals

- No live browser run, no real package run through a real front proxy, and no real movie played through an extension.
- The validated https Aether URL import is not in this slice. Only the bounded upload route exists, and an Aether body under the cap answers 501.
- The pending store cap is per subject instead of global, so total pending bytes are no longer globally bounded across many subjects. The five minute TTL still applies.
- Extension error codes such as `EXT_CONSENT_REQUIRED` and `EXT_PENDING_EXPIRED` still map to HTTP 500 with the correct typed code, so clients key on the code.
- The 1 MB invoke cap means a base64 `.mqx` over roughly 750 KB of raw bytes must use the raw upload route.
- Smaller coverage gaps were closed by code inspection rather than separate tests, including a smuggled role or `tenantId` in remove args and a cross-tenant inspect diff.

If the desktop core is ever resynced from this codebase, the sibling path based inspect, install, remove, toggle, health and logs service methods were renamed to scoped upload based replacements. No desktop edit is made now.

## Phase 3b: extension_verify and extension_progress

Status as of 2026-12-11. This is the Phase 3b slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted. Phase 1a is committed at e9b8492, Phase 1b at 60b6085, Phase 2a at dc69056 and Phase 3a at 460a70b. A SubQ worker implemented Phase 3b in seven Rust files and Muse Ember reviewed and accepted it for writeback and local commit with no fix required.

### Code changes

- `extension_verify` and `extension_progress` are new web dispatch arms in `src-tauri/src/server/dispatch.rs`. Both are bound to the verified subject tenant.
- `extension_progress` is an or-pattern alias with `extension_progress_set` at `dispatch.rs:95`. Both names reach the same tenant-bound handler, the same strict input validation and return `ProgressSummary`.
- The bundled frontend already calls `extension_progress`: `src/lib/api.ts:2719` sends the matching nine fields (`extensionId`, `tmdbId`, `type`, `season`, `episode`, `event`, `positionSec`, `durationSec`, `paused`).
- Verify uses the real scoped resolve path with a tenant-keyed cache. It resolves once per call, runs no package code beyond that resolve path, and the result carries no package secrets.
- Progress writes playback, history and library rows in the caller tenant only. The copied 95 percent stopped completion rule and the history insert and soft delete rules are preserved.
- Cross-tenant ids answer not found. A url, header, token or path supplied by the WebView is rejected by `deny_unknown_fields` on the argument wrapper and the input types. A missing proof and the reserved subject answer 401.
- The seven Rust files are `src-tauri/src/db/scoped.rs`, `src-tauri/src/db/stremio.rs`, `src-tauri/src/domain.rs`, `src-tauri/src/ext/pstream.rs`, `src-tauri/src/ext/service.rs`, `src-tauri/src/server/dispatch.rs` and `src-tauri/src/server/mod.rs`.
- Same-origin stream route, native playback, `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` are unchanged. No desktop change is needed.

### Gate and verification

Reviewer gate rerun on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 613 passed, 0 failed, 3 ignored, `git diff --check` clean.

Seven new tests in `src-tauri/src/server/mod.rs` cover the missing or reserved subject, WebView supplied url, header, token or path, cross-tenant not found for verify and for both progress names, one real resolve with no leaked package secrets, and tenant writes for both progress names.

This writeback session re-ran `cargo fmt --all -- --check` (exit 0), `cargo clippy --all-targets -- -D warnings` (exit 0), `cargo test` (613 passed, 0 failed, 3 ignored) and `git diff --check` (clean) on the same working tree.

### Header-bearing unverified rows

The reviewer judged a header-bearing row that answers unverified as honest and acceptable under decision 3. Such a row is Unknown, not Dead; it is not cached, and loopback stays off. A direct server-side probe is a possible future enhancement.

### What remains NOT_IMPLEMENTED

`extension_run`, `extension_open`, `browser_check_probe`, `browser_check_open`, `browser_check_poll`, `browser_check_cancel`, `aether_pack_import`, the fork commands and the CloudStream commands still answer the structured `NOT_IMPLEMENTED` error with HTTP 501.

### Honest limits and residuals

- No live browser run, no real front proxy end to end and no real movie played.
- `extension_progress` was not exercised through the actual bundled frontend.
- No headerless row proved `alive: true` end to end on the web; the alive probe path rests on pre-existing service tests.
- Cross-tenant cache isolation and library `last_activity_at` tenant scoping are code inspected only, not directly asserted.
- Series progress with an episode id is not separately tested.
- The delegated maintenance tenant progress path preserves the old behavior.

## Phase 4: Aether pack import

Status as of 2026-12-11. This is the Phase 4 slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted. Decision 1 keeps imports owner-only. Decision 4 is a bounded upload plus a validated https URL import, with no local browser path. Decision 5 keeps the fork and CloudStream commands at 501. Phase 1a is committed at e9b8492, Phase 1b at 60b6085, Phase 2a at dc69056, Phase 3a at 460a70b and Phase 3b at b9b34cc. A SubQ worker implemented Phase 4 in four Rust files and Muse Ember reviewed and accepted it for writeback and local commit with no fix required.

### Code changes

- `aether_pack_import` is a new web dispatch arm in `src-tauri/src/server/dispatch.rs`. It is reachable from an https URL through `/api/invoke`, or from the existing bounded raw upload route `POST /api/extensions/upload/aether`.
- The import is owner-only: the role is read from `users.role` for the verified scope user id, never from a header or request body. A member is refused before any fetch starts.
- `AetherImportArgs` accepts only `source` with `deny_unknown_fields`, so no local filesystem path is expressible from the WebView. The URL and upload branches meet in `AetherPackSource`, which has only `Url` and `Upload` variants.
- `validate_web_pack_url` keeps the desktop origin rules and adds the pack denylist: https only, no userinfo, no non-default port, no private or localhost host, and no denied media host.
- `next_web_redirect_url` pins every redirect hop to the validated pack host and refuses denied hosts before the next request is sent. `fetch_pack_web` uses it; the desktop `fetch_pack` keeps `next_redirect_url`.
- Imports parse with the real Aether parser (`parse_pack`), install tenant scoped in the owner tenant as community trust and disabled by default, and run no package code. The result carries only installed ids, dropped count and warnings.
- The 5 MB Aether cap, 4 MB mqx cap and 1 MB invoke cap are unchanged.
- The same-origin stream route, native playback, `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` were not changed.

### Gate and verification

Reviewer gate rerun on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 619 passed, 0 failed, 3 ignored, `git diff --check` clean.

This writeback session re-ran `cargo fmt --all -- --check` (exit 0), `cargo clippy --all-targets -- -D warnings` (exit 0), `cargo test` (619 passed, 0 failed, 3 ignored) and `git diff --check` (clean) on the same working tree.

Seven new tests cover the import. In `src-tauri/src/ext/aether.rs`: the web URL allowlist, redirects pinned to the pack host, and capped text-only uploaded bytes. In `src-tauri/src/ext/service.rs`: an import installs disabled with community trust and drops a paid-host entry. In `src-tauri/src/server/mod.rs`: owner-only install through the upload route with no code run and no leak, URL import refusing local paths and bad hosts while writing no row, and the missing or reserved subject refusal on both the invoke and upload routes.

### What remains NOT_IMPLEMENTED

`extension_run`, `extension_open`, `browser_check_probe`, `browser_check_open`, `browser_check_poll`, `browser_check_cancel`, `fork_registry_preview`, `fork_registry_import`, `cloudstream_preview` and `cloudstream_import` still answer the structured `NOT_IMPLEMENTED` error with HTTP 501.

### Honest limits and residuals

- No live network fetch, no live redirect server, no browser run and no real movie played in this slice.
- No imported Aether source was executed. The test pack throws if run, and it is installed disabled.
- No production on-disk database upgrade was exercised.
- DNS rebinding is not pinned. Literal private, loopback and link-local hosts are rejected, but a public hostname that resolves to a private address is not checked. This matches the desktop rule. It is judged acceptable because the import is owner-only, a bounded GET with no credentials, and the response is parsed on the server and never returned to the browser.
- The 5 MB cap is tested just over the boundary, not exactly at it.
- A same-id re-import keeps the existing enabled flag. That is pre-existing semantics.
- An explicit `:443` port is normalized away, as on desktop.

Nothing needs to change on the desktop end.

## Phase 4: aether_pack_import

Status as of 2026-12-11. This is the Phase 4 slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted: decision 1 is owner-only imports, decision 4 is a bounded upload plus a validated https URL import with no local browser path, and decision 5 keeps fork and CloudStream at 501. Phase 1a is committed at e9b8492, Phase 1b at 60b6085, Phase 2a at dc69056, Phase 3a at 460a70b and Phase 3b at b9b34cc. A SubQ worker implemented Phase 4 in four Rust files and Muse Ember reviewed and accepted it for writeback and local commit with no fix required. No push was made.

### Code changes

- `aether_pack_import` is a new dispatch arm in `src-tauri/src/server/dispatch.rs`. It is web reachable from an https URL (`{ "source": "https://..." }`, `deny_unknown_fields`) or from the existing bounded upload route `POST /api/extensions/upload/aether`, which now imports the Aether body instead of answering 501.
- The import is owner-only. The role is read from `users.role` on the verified scope, never from a header or request body, and a member answers `EXT_DENIED`.
- No local filesystem path is expressible from the WebView. `AetherPackSource` has only `Url` and `Upload` variants, `read_pack_bytes` takes bytes rather than a path, and a `path` field, a Windows or `/tmp` path, a `file://` URL or an `http://` URL answers `VALIDATION`.
- `validate_web_pack_url` keeps the desktop origin rules and adds the pack denylist: https only, no userinfo, no non-default port, no private or localhost host and no denied media host.
- `next_web_redirect_url` pins every redirect hop to the validated pack host and refuses a denied host before the hop is followed. `fetch_pack_web` uses it with the same 10 second timeout, 5 MB cap and three redirect rechecks as the desktop fetch.
- Imports parse with the real Aether parser. The service installs tenant scoped in the owner tenant as community trust and disabled by default, runs no package code, and returns only installed ids, dropped count and warnings. Logs bind the same tenant and name no URL, host or code.
- The 5 MB Aether cap, 4 MB mqx cap and 1 MB invoke cap are unchanged.
- Same-origin stream route, native playback, `ProxyManager::same_origin` and `PstreamProxy::without_loopback_listener` are unchanged. No desktop change is needed.

### Gate and verification

Reviewer gate rerun on the final diff: `cargo fmt --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 619 passed, 0 failed, 3 ignored, `git diff --check` clean.

The tests cover owner-only import through both routes, a row installed disabled with community trust only in the owner tenant, cross-tenant invisibility with a cross-tenant log read answering not found, no code or credential sentinel in the import result, URL and path refusals, a missing or reserved subject on both routes, and an Aether upload body reaching the real parser instead of 501.

### What remains NOT_IMPLEMENTED

`extension_run`, `extension_open`, `browser_check_probe`, `browser_check_open`, `browser_check_poll`, `browser_check_cancel`, `fork_registry_preview`, `fork_registry_import`, `cloudstream_preview` and `cloudstream_import` still answer the structured `NOT_IMPLEMENTED` error with HTTP 501.

### Honest limits and residuals

- No live network fetch, no live redirect server, no browser run and no real movie played.
- No imported Aether source was executed. The test pack throws if run, and it is installed disabled.
- No production on-disk database upgrade.
- DNS rebinding is not pinned. Literal private loopback and link-local hosts are rejected, but a public hostname resolving to a private address is not checked. This is the same as the desktop rule, judged acceptable because import is owner-only, a bounded GET with no credentials, and the response is parsed server side and never returned to the browser.
- The 5 MB cap is tested just over the boundary, not exactly at it.
- Same-id re-import keeps the existing enabled flag, pre-existing semantics.
- An explicit `:443` port is normalized away as on desktop.

## Phase 5: extension frontend on the web

Status as of 2026-12-11. This is the Phase 5 slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). All five decisions were accepted. Phase 1a is committed at e9b8492, Phase 1b at 60b6085, Phase 2a at dc69056, Phase 3a at 460a70b, Phase 3b at b9b34cc and Phase 4 at 7b4bce5. A worker implemented Phase 5 in six `src/lib` files. It was reviewed, given one precise guard fix, rechecked and accepted for writeback and local commit.

### Code changes

- The six files are `src/lib/api.ts`, `src/lib/ipc.ts`, `src/lib/components/ExtensionsPage.svelte`, `src/lib/components/PermissionSheet.svelte`, `src/lib/components/Player.svelte` and `src/lib/components/PstreamStreams.svelte`.
- Web upload replaced both desktop file pickers for `.mqx` packages and Aether packs. The browser reads the chosen file into bytes and posts them to the bounded raw route (`/api/extensions/upload/mqx` and `/api/extensions/upload/aether`), which keeps the 4 MB `.mqx` cap and the 5 MB Aether cap. No browser filesystem path is sent, and the desktop dialog plugin is no longer imported by the page.
- `aetherPackUpload` reports installed names, dropped entries and warnings. `extensionInspect` now takes bytes instead of a path.
- Enabled commands: `extension_list`, `extension_plan`, `extension_verify`, `extension_progress`, `extension_inspect`, `extension_install`, `extension_remove`, `extension_toggle`, `extension_health`, `extension_logs` and `aether_pack_import`.
- Owner-only actions are labelled in the page. Enforcement stays server side through `EXT_DENIED`; there is no client-side role logic.
- Still 501, and disabled with honest reasons: `extension_run`, `extension_open`, `browser_check_probe`, `browser_check_open`, `browser_check_poll`, `browser_check_cancel`, `fork_registry_preview`, `fork_registry_import`, `cloudstream_preview` and `cloudstream_import`.
- The guard fix added `|| !desktop` and web reason titles to both the fork and CloudStream import buttons at `ExtensionsPage.svelte` lines 1427 and 1590.
- Smaller honest-copy changes: storage is described as an encrypted server store instead of DPAPI; a failed extension load says "You are offline" when the transport is unreachable; `ipc.ts` maps an unreachable server to `NETWORK_OFFLINE`; Player shows a 501 notice when the browser check probe is unavailable; PstreamStreams disables the open-link handoff on the web with an honest title.
- Desktop end needs no change. In a Tauri shell the previous behaviour remains because `desktop` is true.

### Gate and browser evidence

- Gate re-run by the reviewer on the final tree: `pnpm check` exit 0 with 0 errors and 0 warnings; `pnpm build` exit 0 with only the pre-existing chunk-size warning.
- This writeback session re-ran `pnpm check` on the same working tree: exit 0, 0 errors, 0 warnings. `pnpm build` and the browser pass were not rerun here.
- The reviewer's own browser pass at 1440x900 and 390x844 reproduced owner install, Aether upload import, remove, member toggle, health logs and denials, Escape, the offline notice, and built-in sample playback with quality subtitle and PiP controls. The built-in sample used was `flower`, not a real movie.
- The reviewer restored `dist` after the build and deleted the new hashed assets, so only the six `src/lib` files are in the tree.

### Honest limits and residuals

- The picker and player `extension_run` 501 framing is imperfect for a permanent 501. This slice did not change it.
- Verifying through the picker and the browser-check note are unreachable on the web until `extension_run` exists. That was verified by code only.
- Open-link gating and the browser-check note tweaks are correct by code, but the browser did not reach them.
- The mobile sidebar squeeze at 390px is pre-existing app shell behaviour, not introduced by Phase 5.
- Keyboard refocus after a toggle is pre-existing shared behaviour.
- The reviewer pass had two untraced HTTP 500 console resource errors.
- Empty and loading states were verified by code only, because built-ins are always seeded and local responses are fast.
- No `cargo test` was rerun by the reviewer because Rust is unchanged.
- No push was made; the Phase 5 commit is local only.

## Closing slice: extension_run and subject-scoped TMDB keys

Status as of 2026-12-11. This is the closing slice of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`) and the same owner decision note (`6bd7bd29-3085-4655-a7bb-9b4f23129e3e`). Phases 1a to 5 are local commits through fdbec2b, plus the doc dedup cc12bba, which is current HEAD. It closed the last two web gaps the final live proof showed. That proof found a real Aether HLS stream played through the same-origin route with `currentTime` advancing and `readyState` 4, but the product Play button was blocked by `extension_run` 501, and web settings could not save a TMDB key because `tmdb_set_key` was 501. The GoT and caption requests answered upstream 502, which is not a product defect. Muse Ember reviewed the slice independently and accepted it for writeback and local commit with no blocker.

The code slice is ten modified tracked files with 906 insertions and 67 deletions: `src-tauri/src/ext/pstream.rs`, `src-tauri/src/ext/service.rs`, `src-tauri/src/security/keyring.rs`, `src-tauri/src/server/dispatch.rs`, `src-tauri/src/server/mod.rs`, `src-tauri/src/state.rs`, `src-tauri/src/tmdb/client.rs`, `src-tauri/src/tmdb/service.rs`, `src/lib/components/ExtensionsPage.svelte` and `src/lib/components/PstreamStreams.svelte`. This writeback session changed no code.

### Code changes

- `extension_run` is a new web dispatch arm in `src-tauri/src/server/dispatch.rs`, with tenant scope taken from the verified proxy identity. Its strict argument shape is `extensionId`, `op` and an optional `args` object, and the argument keys are checked per op, so a URL, header map, token or filesystem path is refused before package code runs.
- The accepted ops are `pstream.resolve`, `catalog.list`, `catalog.search`, `metadata.get` and `availability.list`. `pstream.embed`, `stream.resolve` and `health.check` are refused with typed reasons that name `extension_plan` and `extension_health`.
- `pstream.resolve` is sanitised for the browser by `run_scoped_web` and `sanitize_web_run` in `src-tauri/src/ext/service.rs`. A header-bearing source row is registered on the authenticated same-origin `/extension-stream` route, and the row URL becomes that route path while the upstream URL and headers stay in Rust. A headerless row carries no URL. Caption URLs are cleared while counts and labels stay. Embed URLs become `source-link-{index}` placeholders while `embedResolvers` stay.
- `tmdb_set_key`, `tmdb_test_key` and `tmdb_clear_key` are new web dispatch arms. Each key is validated with `Credential::from_key`, and only the secret is stored, in the subject-namespaced `tmdb:subject:{subject}` encrypted store entry under `APP_SECRET_KEY`. The answers carry only `keyPresent`, `keyKind` and `demoMode`. The value is never returned, logged or written to a repo file.
- A caller with no own key falls back to the deployment default when that default was set at startup. A malformed stored own key yields demo mode rather than borrowing the default. A clear removes only the caller's entry and cannot delete the deployment default.
- All catalog commands (`catalog_home`, `catalog_search`, `catalog_browse`, `calendar`, `title_detail`, `season_detail`), plus `app_info` and `bootstrap`, use `tmdb_for(subject)` so a caller's own key is the one read.
- `ExtensionsPage.svelte` enables Test catalog on web again and drops the 501 note. `PstreamStreams.svelte` names the authenticated server route in the picker footer on web. The desktop Tauri path is unchanged.
- Still 501 and unchanged: `extension_open`, `browser_check_probe`, `browser_check_open`, `browser_check_poll`, `browser_check_cancel`, `fork_registry_preview`, `fork_registry_import`, `cloudstream_preview` and `cloudstream_import`.

### Gate and reviewer verdict

Muse Ember re-ran the gates independently on the final tree: `cargo fmt --all -- --check` exit 0, `cargo clippy --all-targets -- -D warnings` exit 0, `cargo test` 628 passed, 0 failed, 3 ignored, `pnpm check` 0 errors and 0 warnings, `pnpm build` exit 0 with only the pre-existing chunk-size warning, and `git diff --check` clean. The reviewer restored `dist` and deleted the three new hashed assets. The verdict was accept for writeback and local commit with no blocker, after reading the full diff and comparing it against the read-only Marquee Desktop implementation.

The new tests cover a missing or reserved subject, a smuggled url, header, token or path, a cross-tenant extension id, Aether row sanitisation with another tenant answering 404 on the entry, the builtin catalog, subject-scoped set and clear with no value returned, cross-subject and cross-tenant key isolation, smuggled fields, and encrypted namespaced storage.

### Honest limits and residuals

No real playback proof and no live TMDB call were run by the reviewer. The TMDB live smoke test stays ignored, and the gate runs used dummy credentials and a mock upstream. No real movie is claimed to have played. That no-real-movie statement is superseded by the final live proof through the product UI recorded below.

1. Background season-episode refresh inside `extension_plan` uses only the deployment credential through `read_tmdb_key` at `ext/service.rs` lines 2129 to 2134, so a subject with only their own key and no deployment default misses that background episode cache. Playback itself is unaffected because numbers come from plan input and `season_detail` uses `tmdb_for(subject)`. Precise later fix: thread the verified subject or a ready `TmdbService` view through `plan_scoped` and `plan_in` into `ensure_season_episodes`.
2. `SettingsPage.svelte` line 304 always says "Key cleared. Using the demo catalogue." even when a deployment default exists. State stays correct, only the copy is wrong. A conditional on `result.demoMode` fixes it later.
3. Proxy entries have no eviction: resolve-time registration in `sanitize_web_run` and the pre-existing plan path both insert into `PstreamProxy.entries`, which is never pruned. Authenticated tenants only; TTL or eviction is a later hardening item.
4. One header-bearing row with an invalid or over-2048-character URL fails the whole `pstream.resolve` answer rather than dropping that row. Such a row was never playable; the picker isolates failures per package.
5. The `PstreamStreams` Open link button is honestly disabled on web with a tooltip because `extension_open` stays 501, but the summary copy at lines 877 to 879 still says source links open in the browser. Cosmetic.
6. Pre-existing and unchanged: `extension_plan` returns a direct upstream URL for headerless web-decoder rows by design and `prepare_plan` rewrites only native-decoder variants. No headers or secrets are in that path; it was accepted with earlier phases and is flagged here for accuracy only.

No push was made. Remote main remains at aca70bd, and this closing slice is a local commit only.

## Final live proof through the product UI

Status as of 2026-12-11. This is the final live proof of the same plan (`654d0ea3-8593-49f8-bda3-4a3f4abaf8aa`), run by a verification child at HEAD 559e5eb. A real movie played through the product Play button, so this supersedes the earlier no-real-movie statement in the closing slice above. No push was made.

### Setup

- Fresh build: `cargo build --manifest-path src-tauri/Cargo.toml --bin marquee-self-hosted-server`, new binary at 12:19:53. The frontend was built into a temporary dist with `pnpm exec vite build --outDir <temp> --emptyOutDir`.
- The server ran on loopback `127.0.0.1:18831` with a temporary data dir and process-only `FRONT_PROXY_SHARED_SECRET` and `APP_SECRET_KEY`, fronted by a minimal proof-injecting Node proxy on `127.0.0.1:18834` with subject `verify-owner`. Direct `GET /healthz` without proof answered 401; through the proxy it answered 200.
- Aether import: `POST /api/extensions/upload/aether` with `extensions/aether-source-pack.json` returned installed `app.marquee.aether`, dropped 0 and empty warnings. The pack was then enabled.
- TMDB key: saved through the product Settings page, with the value typed from the private secret file into `#tmdb-key` and the Save key button clicked. `tmdb_set_key` returned 200, the page showed "Key saved. Live data is now on." and the field cleared. `bootstrap` then returned `demoMode=false`, `tmdbKeyPresent=true` and `tmdbKeyKind=api_key`. The key value was never printed, logged, copied or written anywhere.

### Iron Man (TMDB 1726) through the actual product UI

- The detail Aether block showed one stream, one via proxy, zero with subtitles, zero source links, zero verified and one may work. The Play control appeared enabled with aria-label "Play HLS from Aether in Marquee", and a real mouse click moved the app to `#/watch/tmdb%3Amovie%3A1726`.
- Video samples, one per second: `currentTime` 1.16, 2.17, 3.18, 4.19, 5.2, 6.21, 7.22, 8.23, 9.24, 10.25. `readyState` 4 throughout, `paused` false, duration 7561.68, `video.error` null, buffered end grew from 20.02 to 110.02, `textTracks` empty, player text `0:10 / 2:06:00`.
- Every `/extension-stream` response was 200, and `extension_progress` answered 200 during playback. `continue_list` afterwards holds Iron Man with `positionSec` 10, `durationSec` 7560 and `lastSource` player.
- The console showed only 501 resource errors for the still-unimplemented commands `image_cache_resolve`, `image_cache_stats`, `media_server_list`, `stremio_addon_list` and `browser_check_probe`, with no page errors.
- A real movie played through the product Play button: yes, observed.

### What did not play

- Game of Thrones 1399 S1E1: the Play control appeared and a click opened `#/watch/tmdb%3Atv%3A1399`, but the player showed "This stream did not start. The source answered 502." with no video element, and the `/extension-stream` request answered 502. This is an upstream Aether failure, not a product defect.
- Captions: the Aether subtitle service answered 502 for both titles, including when requested directly outside Marquee. Both source blocks reported zero with subtitles and no text track existed, so caption visibility could not be observed. This is provider side, not a product defect.

Unverified: caption rendering, audio output, GoT playback while the upstream is down, a member-role user, and any browser other than Edge. No product defect was found.

Cleanup: the server and proxy were stopped, the ports were no longer listening, the temp folder was deleted and no background process remained. The verification left `git status` unchanged: no tracked file changed and nothing was staged.

## Instance-wide owner packs

Status as of 2026-12-22. This slice is an outside contribution from Mike Bros. Before it, a community pack reached nobody but the owner: members cannot install, and the owner's install lived only in the owner's tenant. The owner's stated intent is that the owner controls which packs are added and everyone can use them. Moving members into the owner's tenant was rejected, because library, playback state and history are keyed by tenant and everyone would share one watch history.

### Owner approval (2026-12-23)

The owner approved instance-wide owner packs for this small trusted homelab on
2026-12-23. Updates keep each tenant's enabled flag without a re-consent
reset, so a member who turned a pack on stays on after the owner updates it.
The honest limits and residuals recorded above still apply.

### Design

- Packs stay per tenant under `PRIMARY KEY (tenant_id, id)`, the same shape built-ins use. No new table and no migration were added.
- The owner's tenant is the only source. `db::scoped::owner_tenant_id` reads it from `users.role` and `tenant_members`, and answers none when no owner exists or the owner has more than one membership, so an ambiguous owner shares nothing.
- `db::extensions::share_community` copies community rows from the owner's tenant into the other tenants in one `INSERT ... SELECT ... ON CONFLICT(tenant_id, id)` statement, so the code and manifest come only from the owner's row. Built-in rows, rows with any other trust and the maintenance tenant are never written.
- A new copy starts disabled. A member enables their own copy, which keeps the consent rule: nobody runs a package they did not turn on. The owner's own row keeps the existing rule, enabled after a consented `.mqx` install and disabled after an Aether import.
- A same-id update rewrites code, manifest and quotas in every tenant and clears each copy's last error and health result. Each tenant keeps its enabled flag, storage and logs. A copy whose code and manifest already match is not touched.
- An owner remove deletes the package from every tenant except the maintenance tenant. Storage and logs cascade per tenant through the existing composite foreign keys.
- `join_member` copies the owner's packs into the new tenant right after the built-ins, inside the same claim transaction.
- `AppState::new` runs the same copy for every tenant at startup, after the built-in seeding. That backfills packs the owner installed before this slice, and it is idempotent.
- Install, Aether import and remove run in one transaction per package, so the owner's row and every copy change together. The verify cache is cleared for every tenant when the owner's change reached other tenants.

### Unchanged boundaries

- `extension_install`, `extension_remove` and `aether_pack_import` are still owner-only, with the role read from `users.role`. A role or `tenantId` in the body is refused by `deny_unknown_fields`, and a role or tenant header is ignored.
- The scoped helpers share or unshare only when the caller is the owner acting in the owner's tenant. A member scope that reached them would change only its own tenant.
- Enabled flag, storage, logs, health, last error and the verify cache stay per tenant. Trust is assigned by the server. Built-ins are unchanged.

### Wire and frontend

- `ExtensionInfo` gains `ownerManaged`, sent only when true: on a member's community row whose id the owner's tenant also holds as community. It reveals nothing beyond rows the member already has. No code or manifest JSON reaches the wire.
- `ExtensionsPage.svelte` shows an "Added by the server owner" badge on such rows and hides their Remove button. The owner's remove prompt now says the package is removed for everyone. The server still enforces both rules.

### Tests and gate

Five new tests and one updated test. In `src-tauri/src/server/mod.rs`: an owner install reaches the member disabled with the same code hash; each tenant toggles its own copy; storage and logs stay in the tenant that wrote them; an update changes the code everywhere and keeps the member's flag, storage and logs; a member who joins later gets the current version; and an owner remove clears every tenant's rows, storage and logs while built-ins stay. A second test proves a member cannot install or remove with a smuggled role or `tenantId` in the body or in headers. In `src-tauri/src/db/scoped.rs`: the startup backfill copies once, starts disabled, is idempotent and skips the maintenance tenant; a member scope never shares or unshares; and no owner or an ambiguous owner shares nothing. The Phase 4 Aether import test now expects the member's disabled copy and an empty member log view instead of not found.

Gate run on this tree: `cargo fmt --check` clean, `cargo clippy --all-targets -- -D warnings` clean, `cargo test` 695 passed, 0 failed, 3 ignored, `pnpm check` 0 errors and 0 warnings, `pnpm test` 9 passed, `pnpm build` exit 0 with only the pre-existing chunk-size warning. `dist` was restored after the build.

### Honest limits and residuals

- No live browser run and no real front proxy run in this slice.
- The startup backfill is tested through `share_owner_packs`, not through a restart of the real server binary on an on-disk database.
- A community row a member tenant already held before this slice, under an id the current owner does not have, stays in that tenant. That can only happen after a console role transfer. Under an id the owner does have, the owner's code replaces it at startup.
- After a console role transfer, the new owner's tenant becomes the source. Packs the old owner added are already in every tenant, so nothing is lost.
- Per-tenant copies multiply stored code by the number of tenants. For a homelab that is small, and it keeps every runtime path tenant-bound without a second lookup.
