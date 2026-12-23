# Architecture

Status: current build, see `VERSION` (0.1.0). This document describes the
self-hosted product as implemented. It is not the architecture of the Marquee
desktop app, which is a separate product with its own document.

## Product shape

Marquee Self-Hosted is a multi-user web application for a homelab. The operator
runs one server and one front proxy on hardware they control, and users reach
the product through a browser. It finds, tracks and plays films, series and
anime from services a user already pays for and from media libraries they own.

- Paid services: official search or watch page, opened in the browser.
- Playable: Jellyfin and Plex streams, public-domain sources, and streams from
  a source pack the user installs.
- Not supported: DRM, paid-service embeds, torrents, IPTV and a public
  extension registry.

The product goal and boundaries are in
[Product Charter](docs/PRODUCT-CHARTER.md).

## Stack

| Layer | Choice |
|---|---|
| Server | Rust, axum, Tokio |
| Frontend | Svelte 5 with runes, TypeScript, Vite |
| Styling | Tailwind CSS 4 with the Ember token set |
| Database | SQLite in WAL mode, checked-in migrations |
| Secrets | Encrypted JSON secret store on the data volume, keyed by `APP_SECRET_KEY` |
| Identity | One front proxy, proof-checked identity headers |
| Extensions | QuickJS through rquickjs |
| Player | HTML5 video and hls.js in the browser; server-side mpv bridge for native formats |
| Metadata | TMDB |
| Media servers | Jellyfin and Plex |
| Packaging | Multi-stage Docker image, internal-network compose example |

## System map

```text
Browser (Svelte 5)
  |  same-origin HTTP: static files and POST /api/invoke
  v
Front proxy (operator supplied)
  |  x-marquee-proxy-proof + Remote-User
  v
axum server (Rust)
  |-- Proof and identity middleware (every route)
  |-- /api/invoke command dispatch
  |-- Static frontend from dist
  |-- Media proxy routes (/media/...)
  |-- Native player bridge (server mpv, HLS to the browser)
  |-- SQLite WAL on the data volume
  |-- Encrypted secret store on the data volume
  |-- TMDB client
  |-- Jellyfin and Plex clients
  |-- Stremio addon client
  |-- QuickJS extension host
  v
Data volume (/data)
```

## Request path

1. The front proxy signs the user in and adds the proof header and
   `Remote-User`.
2. Middleware checks the proof and validates the subject. A request without
   both is rejected with HTTP 401, including `/healthz` and static files.
3. `POST /api/invoke` takes `{ command, args }` and returns the command result
   as JSON, or the shared error envelope (`code`, `message`, `diagnosticsId`,
   optional `retryAfterSec` and `externalUrl`) with a matching HTTP status.
4. The command resolves the caller's user and tenant from the stored rows, then
   runs through the scoped data module or a tenant-bound service.
5. Every other GET and HEAD request serves the built frontend, with a single
   page fallback for paths without a file extension.

A command that is not implemented returns the typed `NOT_IMPLEMENTED` error
with HTTP 501. It is never silently ignored and never reported as success.

## Identity and tenancy

- One front proxy does sign in. It is the only trusted identity source.
- The subject from `Remote-User` is the stable key. A later move to OIDC keeps
  the same key.
- On an unclaimed install, the first verified subject claims the owner role in
  one transaction. Later subjects join as members with their own tenant.
- The caller's scope comes from `users` and `tenant_members`, never from a
  request argument.
- Cross-tenant targets answer as not found, not forbidden.
- Role changes happen only on the server console, which is not mounted on the
  HTTP router.

The contract is in [Identity and trust](docs/IDENTITY-TRUST.md). The design
record is in
[Identity and isolation design](docs/IDENTITY-AND-ISOLATION-DESIGN.md).

## Data model

Migrations `0001` to `0011` are checked in under `src-tauri/migrations/`. A
shipped migration is never edited; a schema change is a new migration.

- Identity: `users`, `tenants`, `tenant_members`.
- User-owned rows: `settings`, `library`, `playback_state`, `history`,
  `media_servers`, `media_playback`, `extensions`, `extension_storage`,
  `extension_logs`, `stremio_addons`.
- Shared metadata: `titles`, `external_ids`, `seasons`, `episodes`,
  `providers`, `offers`, `sources`, `api_cache`, `anime_entry_map`.

Every user-owned table carries a scope column, and its indexes start with that
scope. Shared catalog metadata is stored once for the deployment. See
[Per-user scoping](docs/PER-USER-SCOPING.md).

## Frontend

```text
src/
  App.svelte              shell and routes
  app.css                 Ember tokens, bundled fonts and primitives
  lib/
    api.ts                typed command wrappers
    ipc.ts                HTTP invoke helper
    router.svelte.ts      small hash router
    components/           shell, pages, cards, player, dialogs, extension UI
    data/                 demo catalogue and TMDB image helpers
    state/                rune stores for app, home, browse, calendar,
                          continue, Jellyfin and offers
    player/               playback progress, quality, subtitles and sources
```

The browser preview uses the demo catalogue and never contacts TMDB, Jellyfin
or Plex. The deployed build talks to the server over the same-origin invoke
endpoint. The transport swap is recorded in
[Frontend adaptation](docs/FRONTEND-ADAPTATION.md) and its polish in
[Frontend polish](docs/FRONTEND-POLISH.md).

## Rust modules

```text
src-tauri/src/
  main.rs        startup, configuration, console subcommand
  lib.rs         module declarations
  server/        axum router, dispatch, config, front proxy, console,
                 media routes, native player, browser check, Stremio,
                 external open
  db/            migrations, settings, catalog, library, media, extensions,
                 stremio, cache, scoped web data access
  tmdb/          client, models, normalize, service
  jellyfin/      client, service, url, mock
  plex/          auth, client, service, url
  stremio/       client, resolve, service, mock
  anilist/       client, models, resolver
  ext/           host, manifest, package, install, net, result, service,
                 builtin, aether, fork, cloudstream, pstream, pstream_proxy
  availability/  provider link registry and URL validation
  browse.rs      discover filters and page rules
  calendar.rs    air-date window and grouping rules
  player.rs      playback plans and format hints
  proxy.rs       media server proxy core
  image_cache.rs artwork fetch, resize, WebP, prune and stats
  media_server_url.rs  media server origin rules
  profiling/     opt-in metrics registry, middleware and process sampling
  security/      encrypted secret store
  storage_crypto.rs    secret encryption
  error.rs       typed envelope and diagnostics ids
  state.rs       shared application state
```

## Playback

- Jellyfin and Plex plans are resolved by Rust from stored server rows. The
  browser receives a same-origin media URL, never a token.
- `/media/...` routes are authenticated, resolve the server within the
  caller's tenant, and forward only to the stored origin.
- Formats the browser cannot play are decoded by the server-side mpv bridge and
  delivered as HLS. The browser never supplies an mpv option, a command or an
  upstream URL.
- Progress saves locally first and then reports to the media server.

See [Media proxy routes](docs/MEDIA-PROXY-ROUTES.md),
[Media server web](docs/MEDIA-SERVER-WEB.md),
[Native playback](docs/LIBMPV-NATIVE-PLAYBACK.md) and
[Native playback hardening](docs/NATIVE-PLAYBACK-HARDENING.md).

## Extensions

Extensions run in a fresh QuickJS context per call, with a frozen bridge, a
host allowlist, deadlines, a memory cap and no ambient operating system access.
Packages remain per-tenant rows under `(tenant_id, id)`, and every extension
command binds the caller's tenant. Owner-installed community packs are copied
from the owner tenant into every tenant: the owner controls install, update
and remove, and each member enables their own copy. The maintenance tenant is
excluded. Aether pack import is owner-only and disabled by default.

See [Extension packs](docs/EXTENSION-PACKS.md).

## Deployment

The Dockerfile has three stages: a Node frontend build, a Rust server build and
a small Debian runtime. The runtime runs as a non-root user, serves from
`/app/dist`, and stores state under `/data`.

- `APP_SECRET_KEY` and `FRONT_PROXY_SHARED_SECRET` are required.
- `MARQUEE_BIND_ADDR`, `MARQUEE_DATA_DIR`, `MARQUEE_DIST_DIR` and
  `MARQUEE_SECRET_STORE_PATH` configure the server.
- The compose example publishes no app port and joins an internal network with
  the front proxy.

See [Container packaging](docs/CONTAINER-PACKAGING.md).

## Versioning

`VERSION` is the single version source, currently `0.1.0`. It matches
`package.json`, `src-tauri/Cargo.toml` and the `v0.1.0` tag. Release history is
in [CHANGELOG.md](CHANGELOG.md) and the release record is in
[Release v0.1.0](docs/RELEASE-V0.1.0.md).

## Tests

- Rust unit and integration tests cover migrations, scoped data access, the
  front proxy middleware, command dispatch, TMDB parsing, Jellyfin and Plex
  clients, Stremio resolution, the extension host, the media proxy, native
  playback sessions and the secret store.
- `pnpm check` runs svelte-check and TypeScript.
- `pnpm test` runs the frontend tests.
- `pnpm build` runs the production Vite build.
- The CI workflow in `.github/workflows/ci.yml` runs the Rust and frontend
  gates on pushes and pull requests to `main` and `staging`.

## Where the detail lives

- [Product Charter](docs/PRODUCT-CHARTER.md): goal and approved decisions.
- [Delivery Contract](docs/DELIVERY-CONTRACT.md): proof and slice rules.
- [Headless baseline](docs/HEADLESS-BASELINE.md): the server foundation.
- [Identity and trust](docs/IDENTITY-TRUST.md): the trust boundary.
- [Per-user scoping](docs/PER-USER-SCOPING.md): the tenant base.
- [Container packaging](docs/CONTAINER-PACKAGING.md): image, volume and proxy.
- [Profiling](docs/PROFILING.md): the opt-in metrics mode for hosts.
- [Source and release](docs/SOURCE-AND-RELEASE.md): where the source lives.
