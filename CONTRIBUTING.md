# Contributing

Marquee Self-Hosted is a self-hosted, multi-user product for a homelab. The
repository is public, and contributions are by invitation. Open an issue before
starting a large change.

## Setup

### Docker

Build the image from the repository root:

```bash
docker build -t marquee-self-hosted:local .
```

Run it behind a front proxy. `compose.example.yaml` shows the shape: an
internal network, a data volume and no published app port.

### Local server build

- Node 22 or newer and pnpm 10.
- Rust stable.
- Optional for native playback: `mpv` and `ffmpeg` on the server path, or
  `MARQUEE_MPV_BIN` and `MARQUEE_FFMPEG_BIN` pointing at them.

```bash
pnpm install
pnpm build
cargo build --release --manifest-path src-tauri/Cargo.toml
```

Run the server binary with the deployment configuration below.

## Configuration

Names only. Values come from the host environment or an untracked env file and
never enter the repository.

- `APP_SECRET_KEY`: key for the encrypted secret store. Required for secret
  reads and writes; without it they fail closed.
- `FRONT_PROXY_SHARED_SECRET`: proof secret shared with the front proxy.
  Without it every request is rejected.
- `MARQUEE_BIND_ADDR`: listen address. Default `127.0.0.1:8787`; a container
  deployment binds `0.0.0.0:8787` on an internal network.
- `MARQUEE_DATA_DIR`: data folder. Default `data`, or `/data` in the image.
- `MARQUEE_DIST_DIR`: built frontend folder. The image sets `/app/dist`.
- `MARQUEE_SECRET_STORE_PATH`: optional override for the secret store file.
- `MARQUEE_PRIVATE_SERVERS`: optional, comma separated `host:port` list of
  media servers on private addresses that users may connect to.
- `MARQUEE_MEDIA_SERVER_CA_FILE`: optional PEM file with extra certificate
  authorities to trust for media servers.
- `RUST_LOG`: optional Rust log filter.
- `MARQUEE_PROFILING`: optional, `1` turns on profiling mode. It and its
  options are described in [Profiling](docs/PROFILING.md).

## Front proxy

One front proxy does sign in. On every request it sends the proof header
`x-marquee-proxy-proof` with the value of `FRONT_PROXY_SHARED_SECRET` and the
identity header `Remote-User` with the signed-in subject. The app checks the
proof first and then the subject. A request with no proof, a wrong proof, no
subject or a blank subject is rejected with HTTP 401.

Do not publish the app port. Keep the app on an internal network with the front
proxy as the only other member. The proxy is not shipped in this repository;
you supply it.

## Data volume

Mount one volume at `/data`. It holds:

- `marquee.db`, plus its `-wal` and `-shm` files while the server runs.
- `image-cache/`.
- `marquee-secret-store.json`, unless `MARQUEE_SECRET_STORE_PATH` points
  elsewhere.

Back the volume up as one unit. The secret store is only readable with the same
`APP_SECRET_KEY` that wrote it. The SQLite database is not encrypted as a
whole, so use disk encryption on the host.

## TMDB keys

Each user can save their own TMDB key in Settings. A deployment can also offer
one shared key: the owner saves an optional server key in Settings, or the host
sets `MARQUEE_TMDB_API_KEY`. Requests use the first key that exists in this
order: the user's own key, then the owner's saved server key, then the host key.
A saved key that cannot be used does not fall through to the next one. Saved
keys are stored encrypted in the secret store; the host key comes from the
host environment. The demo catalogue works without a key.

## Checks

Run these before every commit or pull request. They are the CI gates in
`.github/workflows/ci.yml`:

```bash
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
pnpm check
pnpm test
pnpm build
```

The Docker image and the front proxy path are checked by hand. Do not claim a
check passed unless it was run.

## Layout

- `src/` holds the Svelte 5 interface, stores and browser helpers.
- `src-tauri/` holds the Rust server, SQLite access, TMDB, Jellyfin, Plex,
  Stremio, the extension host, the media proxy routes and the native player
  bridge.
- `src-tauri/migrations/` holds checked-in SQLite migrations.
- `docs/` holds the slice records, contracts and decisions.
- `extensions/` holds the embedded extension files.
- `Dockerfile`, `.dockerignore` and `compose.example.yaml` hold the packaging.

## Architecture rules

- Rust owns network, database, secrets, media-server access, the proxy, the
  native player process and the extension host.
- Svelte owns layout, state and interaction. The browser never receives a TMDB
  key, a media server token or a proxy proof secret.
- One front proxy is the only trusted identity source. Identity headers are
  trusted only with proof from that proxy.
- SQLite is the source of truth. Use checked-in migrations. Never edit a
  shipped migration.
- Resolve the caller's scope from the stored user and tenant, never from a
  request argument.
- Cross-tenant targets answer as not found, never as forbidden.
- Keep ids as text on every boundary.
- Use the typed command envelope. Do not add a command that returns a raw stack.
- A paid service can be opened, not played. No embed, scraper, DRM bypass or
  stream resolver.
- An extension can provide a catalog, metadata, availability or a legal stream.
  It cannot read files, start processes, read the environment or call arbitrary
  hosts.
- Keep the UI honest. A disabled action needs a reason. A missing state needs a
  design.

## Style

Write like a person who cares. Short sentences. Plain words. Specific details.

- No em dashes in code, comments, docs, UI copy or commit messages.
- TypeScript is strict. Do not use `any` across the command boundary.
- Rust follows `cargo fmt` and Clippy with warnings as errors.
- Use the Ember tokens in `src/app.css` before adding a one-off value.
- Use tabular Inter numerals for times and counts.
- Icons come from the inline set. No emoji in app chrome.
- Motion is transform and opacity only. Respect reduced motion.

## Commits

Atomic, present tense, one reason. Examples:

- `feat: add Jellyfin direct playback`
- `fix: keep the resume position after a quality switch`
- `docs: record the playback quality slice`

Do not mix a refactor, a behavior change and a version bump in one commit.

## Versioning and changelog

`VERSION` is the only version source. Keep `package.json` and
`src-tauri/Cargo.toml` in step with it when a release is prepared. Update
`CHANGELOG.md` in the same commit as a visible change or a version change.

## Legal boundary

Marquee Self-Hosted ships no content and no source list. It does not play paid
streaming services, bypass DRM, scrape service catalogs or run torrents. Paid
services are opened through their official pages. In-app playback is for
Jellyfin and Plex streams, verified public-domain or Creative Commons sources
and streams from a source pack the user installs.

An extension with a `stream` capability must declare a playable legal kind:
`public-domain`, `creative-commons`, `user-library`, `official-free` or
`local-files`. `paid-service`, `drm` and `unknown` are rejected.

## Security

- Never commit a TMDB key, media server token, cookie, proxy proof secret or
  personal server URL.
- Secrets live in the encrypted secret store on the data volume, keyed by
  `APP_SECRET_KEY`. Do not add a plaintext fallback.
- Do not log Authorization, Cookie, `X-Emby-Token`, `X-Plex-Token` or URLs that
  contain a token.
- Keep the app port unpublished and reachable only through the front proxy.
- Scope every user-owned read and write to the resolved tenant.
- Report vulnerabilities through GitHub Security Advisories, not public issues.

## Review checklist

- The four async states exist: loading, empty, error and offline.
- Keyboard paths and focus rings work.
- A missing image has a designed fallback, not a broken icon.
- A paid service still opens through the handoff path.
- A cross-tenant target returns not found.
- The checks above pass.
- `CHANGELOG.md` is updated.
