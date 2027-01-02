# Source and release

This note records where the Marquee Self-Hosted source lives and how releases work. Marquee Self-Hosted is a separate self-hosted, multi-user product for a homelab. It is not a refactor of the Marquee desktop app.

## Source

- The repository is `graynb25/marquee-self-hosted` and is public.
- The repository uses SHA-256 object format to match the remote.
- The `.opencode` folder is untracked and must stay untracked.
- `main` is the release branch and `staging` is the deployment branch for the home lab. Both are protected: pull request required, required checks `rust` and `frontend`, strict up to date, no force push; merges are squash merges.
- No push, tag or publish happens without an owner instruction.

## Releases

- GitHub releases on `graynb25/marquee-self-hosted` are the release path. Publishing a release runs `.github/workflows/docker-release.yml`, which checks that the tag is on `main` and matches `VERSION`, builds the `linux/amd64` image from the tagged commit and pushes `ghcr.io/graynb25/marquee-self-hosted:<version>`. When the release is the current version on `main` and not a prerelease it also pushes `<major>.<minor>`, `<major>` and `latest`.
- Release tags are `vMAJOR.MINOR.PATCH` on the release commit on `main` and are not moved after publish.
- Releases carry no tar asset; the published container image tags are the release artifact. `docs/STAGING.md` documents the staging image and the release image flow.
- Release history: v0.1.0 was published on 2026-12-12 with a `linux-amd64` image tar asset. v0.2.0 was published on 2027-01-02 and publishes the container image tags `0.2.0`, `0.2`, `0` and `latest`. See `docs/RELEASE-V0.1.0.md` and `docs/RELEASE-V0.2.0.md`.
- The Marquee desktop releases stay in `marquee-releases`, under the desktop's own assets, versions, `latest.json` feed and signing key. The sibling never reuses or overwrites the desktop `latest.json` feed or the desktop signing key, and the two products never share a release feed or key.

## Current state

- `origin/main` is the v0.2.0 release commit. `VERSION`, `package.json` and `src-tauri/Cargo.toml` all read 0.2.0, and `CHANGELOG.md` carries the 0.2.0 section dated 2027-01-01.
- Release v0.2.0 exists on `graynb25/marquee-self-hosted`, is the latest release, and tag `v0.2.0` points at the release commit on `main`. The image tags `0.2.0`, `0.2`, `0` and `latest` were pushed by `docker-release.yml`. See `docs/RELEASE-V0.2.0.md` for the run id, digest and limits.
- Release v0.1.0 still exists as an earlier release with its image tar asset.
- `origin/staging` is unchanged by the v0.2.0 release and still points at the last promoted staging deploy recorded in `docs/STAGING.md`.
