# Release v0.2.0

This document records release v0.2.0. No secret value, credential, token or personal server URL is recorded here.

## Release state

- Release v0.2.0 exists on `graynb25/marquee-self-hosted`. It is not a draft and it is not a prerelease, and it is the latest release. It was published on 2027-01-02T05:03:21Z.
- Tag `v0.2.0` points at the release bump merge commit `2bb7ad2e95d48e5cfbdd746af74205f9e94a595eb9326f821c18d1a3ce25b43f` on `main`, which is the squash merge of PR #26 "Release 0.2.0".
- All version anchors at `main` read 0.2.0: `VERSION`, `package.json`, `src-tauri/Cargo.toml` and the `marquee-self-hosted` package entry in `src-tauri/Cargo.lock`.
- `CHANGELOG.md` carries the `## 0.2.0 - 2027-01-01` section with all Unreleased entries kept, including the entries for PR #24 and PR #25.
- The `v0.1.0` release and tag are unchanged.

## Changes since v0.1.0

The 0.2.0 changelog section groups the changes as follows, and the merged PRs map to them as below.

### Added

- CI workflow for the Rust and frontend gates on pushes and pull requests to `main` and `staging`.
- Opt-in profiling mode for hosts, off by default: `MARQUEE_PROFILING=1`, in-memory request, command, database, extension, upstream and cache timings, the owner-only `/api/metrics` Prometheus route, optional Server-Timing headers, a periodic resource log line and a metrics-only listener (`docs/PROFILING.md`). PR #13.
- Instance-wide owner packs: an owner-installed community pack is copied into every tenant, disabled until each member enables their own copy; storage, logs and the enabled flag stay per tenant and the maintenance tenant is excluded (`docs/EXTENSION-PACKS.md`). PR #12.
- Complete favicon, PWA and home-screen icon set. PR #14.
- `MARQUEE_PRIVATE_SERVERS` and `MARQUEE_MEDIA_SERVER_CA_FILE` to allow media servers on private addresses and trust a private certificate authority (`docs/OUTBOUND-ACCESS.md`). PR #18.
- One TMDB key for everyone, saved by the owner in Settings or set with `MARQUEE_TMDB_API_KEY`, with a user's own key first. PR #21.
- Knowledge layer with a typed claim graph, append-only evidence store, slice helper and validator gate (`docs/KNOWLEDGE-LAYER.md`). PR #5.
- Staging deploy and release image workflows, including `docker-release.yml` for published GitHub releases. PR #9.

### Changed

- **Action needed for LAN media servers:** private addresses are refused unless the host lists them in `MARQUEE_PRIVATE_SERVERS`; a user's own permission is no longer enough and earlier connections need an entry too. PR #18.
- TMDB pages open from the saved answer while it refreshes, repeated requests for the same page share one TMDB call, opening a title takes one call instead of two, and saved answers older than 14 days are deleted daily. PR #22.
- Jellyfin sign-in starts with Quick Connect so it works on single sign-on servers and falls back to a password when Quick Connect is off. PR #17.
- Jellyfin requests use the documented `Authorization` header instead of the legacy `X-Emby-Token`. PR #17.
- In the browser, connecting a Jellyfin server opens its Quick Connect page with the code filled in so approving takes one click, and addresses can be typed without the https scheme prefix or pasted from the Jellyfin web client. PR #20.

### Fixed

- The example compose file gave the app no way to reach the internet, so TMDB, media servers and addons all failed. PR #18.
- Addresses are checked after DNS resolution, and extension packs can no longer use Tailscale or bracketed IPv6 addresses to reach a private network. PR #18.
- A saved TMDB answer is shown when TMDB rate limits the server instead of an error. PR #22.
- Jellyfin and Plex artwork, including posters, backdrops and thumbnails, has its own pool of eight permits and waits up to 15 seconds before the busy answer so posters no longer stay blank when many load at once. PR #25.
- Two Marquee installs or users connected to the same Jellyfin account no longer sign each other out, and connecting a Jellyfin account again replaces its token instead of failing and leaving a revoked one behind. PR #17.
- Links that open in a new tab no longer report a blocked pop-up when the tab opened. PR #20.
- In the demo catalogue, opening or adding to My List a title it does not have says it is not in the demo catalogue and to turn on live TMDB data in Settings instead of showing a different film, using the frontend `DEMO_TITLE_MISSING` error code rather than `NO_TMDB_KEY`. PR #24.
- The Jellyfin and Plex pages describe playback through the Marquee server's media route, the Jellyfin setup copy mentions the username and password fallback when Quick Connect is off, and Help no longer says web media server playback is not implemented. PR #24.
- Clippy 1.100 findings in the P-Stream proxy and Stremio resume filters. PR #1.
- TMDB key gaps: subject-scoped season cache, validated Save, honest clear copy and owner-only secret store permissions on Unix with an inherited Windows ACL. PR #7.

### Documentation

- Project documentation set: LICENSE, CONTRIBUTING, SECURITY, PRIVACY, CODE_OF_CONDUCT, CHANGELOG, ARCHITECTURE, THIRD-PARTY-NOTICES, editorconfig, gitattributes and the README docs index. PR #3.
- Documentation notes recording approved packs, icons and profiling. PR #15.
- Knowledge layer architecture, claim format, validator gate and reproduction steps. PR #5.

## Container image

- Publishing release v0.2.0 triggered `docker-release.yml` run `53251703538` (event `release`, head commit `2bb7ad2e95d48e5cfbdd746af74205f9e94a595eb9326f821c18d1a3ce25b43f`). The run concluded `success`.
- The run verified that the tag is on `main` and that `VERSION` and the tag version match, with tag `v0.2.0`, version `0.2.0`, prerelease `false` and `current=true`.
- The run built and pushed the `linux/amd64` image to `ghcr.io/graynb25/marquee-self-hosted` with tags `0.2.0`, `0.2`, `0` and `latest`. The four tags all resolve to the same index digest.
- Digest: `sha256:f8a467648609b6eaec365f642e7daf162dfa96448e74a71aebee3edeaea745ee`.
- The build log shows the push of all four tag manifests with that digest, `org.opencontainers.image.version=0.2.0`, `org.opencontainers.image.revision=2bb7ad2e95d48e5cfbdd746af74205f9e94a595eb9326f821c18d1a3ce25b43f` and the `linux/amd64` platform.
- A read-only registry lookup confirmed the package tag list includes `0.2.0`, `0.2`, `0` and `latest`, that each tag's manifest digest equals the digest above, and that the index contains a `linux/amd64` manifest. The GitHub packages API listing was not available to this session because the token lacks the `read:packages` scope; that API returned 403, so the registry lookup was used instead.
- No tar asset is attached to release v0.2.0. The earlier v0.1.0 release tar asset is unchanged.

## Verification run in this release slice

- Local checks on the bump commit before opening PR #26: `cargo metadata --locked` exit 0 with only the `marquee-self-hosted` version line changed in `src-tauri/Cargo.lock`; `cargo fmt --all -- --check` exit 0; `cargo clippy --all-targets -- -D warnings` exit 0; `cargo test` passed with 744 library tests passed, 0 failed, 3 ignored, and 1 integration test passed; `pnpm install --frozen-lockfile`, `pnpm check`, `pnpm test` (55 passed, 0 failed) and `pnpm build` all exit 0; tracked `dist` restored with `git checkout -- dist`.
- PR #26 checks `rust` and `frontend` both SUCCESS with `mergeStateStatus` CLEAN before the squash merge without admin bypass. The bump branch was deleted after merge.
- Tag `v0.2.0` and release v0.2.0 point at the bump merge commit; release readback confirms not draft, not prerelease and latest.
- `docker-release.yml` run `53251703538` steps all succeeded, including verify, build and push, and summarize. Release v0.2.0 was still latest after the run.
- Checks `rust` and `frontend` on the post-release docs PR that adds this document were required green and CLEAN before merge.

## Honest limits and non-claims

- No tar asset is attached to v0.2.0.
- No image signing is claimed. The release workflow builds and pushes the image; no explicit signing step was run or verified in this slice.
- `staging` was not changed by this release and remains at `397ec9d8914ca5b0d8c977beb6f98d8e7133f4fa40f605c9668da73961adce94`.
- This slice did not run a real Jellyfin server, a live TMDB key or a live browser check against the release image. It did not pull and run the published image, and it did not run a live deployment smoke test. The verification is the local checks, the CI checks, the workflow run evidence and the read-only registry tag and digest lookup recorded above.
- Feature limits from the accepted slices are unchanged; see their docs and vault notes, including `docs/RELEASE-V0.1.0.md`, `docs/OUTBOUND-ACCESS.md`, `docs/MEDIA-SERVER-WEB.md`, `docs/MEDIA-PROXY-ROUTES.md`, `docs/PROFILING.md`, `docs/EXTENSION-PACKS.md`, `docs/KNOWLEDGE-LAYER.md` and `docs/STAGING.md`. The image wait queue in the poster proxy remains a low-priority follow-up recorded in the contributor PR #25 slice.
- The GitHub packages API listing was not available without the `read:packages` scope; the public registry tag list and manifest digest lookup confirmed the four published tags instead.

## Scope of this document

This document was added by the post-release docs PR to `main` after release v0.2.0 was published and its image run succeeded. It updates `README.md` and `docs/SOURCE-AND-RELEASE.md` with the v0.2.0 release record as well. No application code, no tag and no release was changed by that docs PR.
