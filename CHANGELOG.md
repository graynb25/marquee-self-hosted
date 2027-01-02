# Changelog

All notable changes to Marquee Self-Hosted. `VERSION` is the version source and
matches `package.json` and `src-tauri/Cargo.toml`.

## 0.2.0 - 2027-01-01

### Added

- CI workflow for the Rust and frontend gates on pushes and pull requests to
  `main` and `staging`.
- Opt-in profiling mode for hosts, off by default. `MARQUEE_PROFILING=1`
  records request, command, database, extension, upstream and cache timings
  in memory and serves them as Prometheus text on the owner-only
  `/api/metrics` route, with optional Server-Timing headers, a periodic
  resource log line and a metrics-only listener. See
  [Profiling](docs/PROFILING.md).
- Instance-wide owner packs: a community pack the owner installs is copied
  into every tenant, disabled until each member enables their own copy. The
  owner controls install, update and remove; storage, logs and the enabled
  flag stay per tenant and the maintenance tenant is excluded. See
  [Extension packs](docs/EXTENSION-PACKS.md).
- Complete favicon, PWA and home-screen icon set for installable web use and
  home-screen launch.

- `MARQUEE_PRIVATE_SERVERS` and `MARQUEE_MEDIA_SERVER_CA_FILE` let a host allow
  media servers on private addresses and trust a private certificate authority.
  See [Outbound access](docs/OUTBOUND-ACCESS.md).

- One TMDB key for everyone, saved by the owner in Settings or set with
  `MARQUEE_TMDB_API_KEY`. A user's own key still comes first.

### Changed

- **Action needed for LAN media servers:** private addresses are refused unless
  the host lists them in `MARQUEE_PRIVATE_SERVERS`. A user's own permission is
  no longer enough, and servers connected earlier need an entry too.
- TMDB pages open from the saved answer while it refreshes, requests for the
  same page share one TMDB call, and opening a title takes one call instead of
  two. Saved answers older than 14 days are deleted daily.
- Jellyfin sign-in starts with Quick Connect, so it works on servers that use
  single sign-on, and falls back to a password when Quick Connect is off. See
  [Media servers](docs/MEDIA-SERVER-WEB.md).
- Jellyfin requests use the documented `Authorization` header instead of the
  legacy `X-Emby-Token`.
- In the browser, connecting a Jellyfin server opens its Quick Connect page with
  the code filled in, so approving takes one click. Addresses can be typed without
  `https://` or pasted from the Jellyfin web client.

### Fixed

- The example compose file gave the app no way to reach the internet, so TMDB,
  media servers and addons all failed.
- Addresses are checked after DNS resolution, and extension packs can no longer
  use Tailscale or bracketed IPv6 addresses to reach a private network.
- A saved TMDB answer is shown when TMDB rate limits the server, instead of an
  error.
- Jellyfin and Plex artwork, including posters, backdrops and thumbnails, no
  longer stay blank when many load at once. They have their own pool of eight
  permits and wait up to 15 seconds before the busy answer.
- Two Marquee installs or users connected to the same Jellyfin account no
  longer sign each other out.
- Connecting a Jellyfin account again replaces its token instead of failing and
  leaving a revoked one behind.
- Links that open in a new tab no longer report a blocked pop-up when the tab
  opened.
- In the demo catalogue, opening or adding to My List a title it does not have
  says it is not in the demo catalogue and to turn on live TMDB data in
  Settings, instead of showing a different film. It uses the frontend
  `DEMO_TITLE_MISSING` error code rather than `NO_TMDB_KEY`.
- The Jellyfin and Plex pages describe playback through the Marquee server's
  media route, the Jellyfin setup copy mentions the username and password
  fallback when Quick Connect is off, and Help no longer says web media server
  playback is not implemented.
- Clippy 1.100 findings in the P-Stream proxy and Stremio resume filters.

## 0.1.0 - 2026-12-12

The first release of Marquee Self-Hosted, a separate self-hosted multi-user
product. It is not a release of the Marquee desktop app.

### Added

- A headless Rust server on axum with a Svelte 5 browser frontend, served from
  one binary. See [Architecture](ARCHITECTURE.md).
- One front proxy trust boundary: proof-checked identity headers, a stable
  subject key and no published app port. See [Identity and trust](docs/IDENTITY-TRUST.md).
- Multi-user tenancy: users, tenants and membership, with the first verified
  subject claiming the owner role and later subjects joining as members. See
  [Per-user scoping](docs/PER-USER-SCOPING.md).
- An encrypted secret store on the data volume, keyed by `APP_SECRET_KEY`, with
  per-user TMDB keys and tenant-namespaced media server and Stremio
  credentials.
- The extension web API: list, plan, stream, install, remove, verify, progress,
  run and Aether pack import, all tenant-bound. See
  [Extension packs](docs/EXTENSION-PACKS.md).
- Jellyfin and Plex library, playback, artwork and progress support on the web
  surface, plus Stremio addon support. See
  [Media server web](docs/MEDIA-SERVER-WEB.md) and [Stremio web](docs/STREMIO-WEB.md).
- Same-origin media proxy routes and a server-side native playback bridge that
  delivers formats the browser cannot play as HLS. See
  [Media proxy routes](docs/MEDIA-PROXY-ROUTES.md) and
  [Native playback](docs/LIBMPV-NATIVE-PLAYBACK.md).
- Docker packaging with a multi-stage image, an internal-network compose
  example and a data volume. See [Container packaging](docs/CONTAINER-PACKAGING.md).
- Continue watching on Home and backend-aware demo labels. See
  [Continue watching and demo labels](docs/CONTINUE-WATCHING-AND-DEMO-LABELS.md).
- Same-origin artwork URLs for Jellyfin and Plex front-page cards. See
  [Media artwork URLs](docs/MEDIA-ARTWORK-URLS.md).

### Verified

The release record in [Release v0.1.0](docs/RELEASE-V0.1.0.md) reports:

- The `linux-amd64` image asset loads with `docker load` and passed a smoke
  test: HTTP 401 without front-proxy proof and HTTP 200 with it, with no
  published ports.
- Real Jellyfin and Plex artwork and playback through the product player, with
  saved resume positions, Continue watching items and no page errors.
- Same-origin `/media/` artwork fixed the earlier blocked external image host.

The connect and private-network denial flows were not re-run for the final
verification, and the release writeback did not rerun the live servers or the
browser passes. See the release record for the exact limits.

### Limits

- Four verification items remain planned for 2026-12-13: headed PiP exit,
  stored-title offers, a real public Stremio addon and a real Cloudflare
  browser challenge. See [Residual verification plan](docs/RESIDUAL-VERIFICATION-PLAN.md).
- No claim is made about those four items in this release.
- Only `linux/amd64` was built and smoked. The compose smoke used a curl
  container as a proxy stand-in, not a real front proxy.
