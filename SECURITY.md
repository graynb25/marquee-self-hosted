# Security

## Reporting a vulnerability

Use GitHub Security Advisories for this repository. Do not open a public issue
with exploit details. Include the affected version, the smallest reproduction
and the impact you can demonstrate.

This is a small, single-maintainer project. Best effort response, usually
within a few days. There is no bug bounty.

## Supported versions

Only the current `main` build is supported. Older builds are not patched.

## Trust boundary

One front proxy does sign in. The app trusts identity headers only with proof
from that proxy.

- The proxy sends `x-marquee-proxy-proof` with the value of
  `FRONT_PROXY_SHARED_SECRET` and `Remote-User` with the signed-in subject.
- The proof comparison hashes both values and compares the digests without
  data-dependent early exit.
- The subject is trimmed and must be non-empty, at most 256 characters and free
  of control characters.
- A request with no proof, a wrong proof, no subject or a blank subject is
  rejected with HTTP 401. The middleware covers `/api/invoke`, `/healthz` and
  static files alike. There is no exemption path.
- The app port is not published. The app joins an internal network and the
  front proxy is the only path in. Publishing the port would create a way into
  the app that is not the sign in path.
- mTLS is an accepted alternative proof in the identity contract. The current
  build implements the shared secret header.

The front proxy is not shipped in this repository. The operator supplies it.

## Identity and tenancy

- The stable subject key from `Remote-User` identifies a user. No email,
  password or application session is stored on a user row.
- On an unclaimed install, the first verified subject claims the owner role in
  one immediate transaction. Later subjects join as members with their own
  tenant.
- The caller's tenant is resolved from the stored user and membership, never
  from a header, query string or request body.
- `src-tauri/src/db/scoped.rs` binds the resolved scope in every statement that
  touches a user-owned row.
- Cross-tenant targets answer as not found, never as forbidden, so row
  existence is not revealed.
- Role changes happen only on the server host through the console subcommand.
  The console is never mounted on the HTTP router.

## Secret handling

- Secrets live in `marquee-secret-store.json` on the data volume, encrypted
  with an authenticated cipher keyed by `APP_SECRET_KEY`. Every value gets a
  fresh random nonce, and a tampered value fails closed.
- `FRONT_PROXY_SHARED_SECRET` and `APP_SECRET_KEY` are deployment input from
  the environment. A missing proof secret rejects every request; a missing
  deployment key makes encrypted secret reads and writes fail.
- TMDB keys are stored encrypted, per user or, when the owner saves one for
  everyone, for the whole server. Only the owner can change the shared key.
- Jellyfin, Plex and Stremio credentials are encrypted and namespaced by
  tenant. A credential stored for one tenant cannot be read, replaced or
  cleared through another tenant's request, even if a caller guesses an id.
- No token belongs in SQLite, the repository, a URL, a log line or a
  screenshot.
- The browser never receives a TMDB key, a media server token or the proxy
  proof secret.

## Threat model

The main risks are:

1. A request that bypasses the front proxy or spoofs identity headers.
2. A cross-tenant read or write through a guessed id.
3. A malicious or compromised extension.
4. A wrong-host or redirect SSRF through a media proxy route.
5. A token leak through logs, error text or a URL.
6. A supply-chain problem in a Rust or npm dependency.

Mitigations:

- Proof-checked identity headers on every route, with no direct app port.
- Tenant-bound statements in the scoped data module, and not found for
  cross-tenant targets.
- The extension host has no filesystem, process, environment, raw socket or
  ambient network access. It uses a frozen bridge with a host allowlist,
  deadlines, memory limits and per-call isolation.
- Media proxy routes are authenticated and same-origin, resolve the media
  server within the caller's tenant, and forward only to the stored server.
  They reject foreign hosts, path escapes and cross-origin redirects.
- Tokens are redacted in logs and errors. Diagnostic messages do not include
  row contents, URLs, cookies or tokens.
- Dependency versions are pinned in `src-tauri/Cargo.lock` and
  `pnpm-lock.yaml`. Run the audit commands before a release.

## Data at rest

The SQLite database is not encrypted as a whole. Library, progress, history,
settings and cached metadata rely on the host account and disk encryption. Turn
on disk encryption for the volume. The secret store is the exception and is
encrypted with `APP_SECRET_KEY`. Back the data volume up as one unit.

## Extension policy

An extension can provide a legal catalog, metadata, availability or a legal
stream. It cannot provide paid-service playback, DRM circumvention, torrents,
arbitrary IPTV or credential theft. A stream extension must declare a playable
legal kind in its manifest. The app ships no public extension registry.

## Out of scope

- A compromised host account or physical access to an unlocked machine.
- A front proxy that is misconfigured, compromised or bypassed at the network
  level.
- A modified build you compiled yourself.
- A third-party service changing its terms or availability data.
- Content you choose to open outside Marquee Self-Hosted.
