# Marquee Self-Hosted

Marquee Self-Hosted is a separate self-hosted, multi-user product for a homelab. It is not a refactor of the Marquee desktop app.

The product goal, approved decisions and boundaries are in [docs/PRODUCT-CHARTER.md](docs/PRODUCT-CHARTER.md).

Status: v0.2.0 is released and tagged `v0.2.0`, published as the latest GitHub release. The release runs `docker-release.yml` and pushes the `linux/amd64` container image to `ghcr.io/graynb25/marquee-self-hosted` with tags `0.2.0`, `0.2`, `0` and `latest`. CI runs the Rust and frontend gates on `main` and `staging`. The product covers the headless server, the browser frontend, multi-user scoping, the extension web API, Jellyfin, Plex and Stremio web support, and server-side native playback. The repository is `graynb25/marquee-self-hosted`. See [CHANGELOG.md](CHANGELOG.md) and [docs/RELEASE-V0.2.0.md](docs/RELEASE-V0.2.0.md).

## Self-host today

- Build locally from the `Dockerfile` (`docker build -t marquee-self-hosted:local .`), or run `pnpm build` plus `cargo build --release` (server manifest `src-tauri/Cargo.toml`) and run the headless server binary.
- Set the required `APP_SECRET_KEY` and `FRONT_PROXY_SHARED_SECRET` from the host environment or an untracked env file. Names only go in tracked files, never values.
- Put one trusted front proxy in front of the app. It does sign in and injects `Remote-User` plus the proof header. That proxy is not shipped in this repo; you supply it.
- Mount a `/data` volume. It holds `marquee.db` and the encrypted secret store (`marquee-secret-store.json`). Back it up as one unit.
- Set one TMDB key for everyone: the owner saves it in Settings, or the host sets `MARQUEE_TMDB_API_KEY`. Anyone can use their own key instead.
- Keep the app on an internal network only and do not publish the app port. `compose.example.yaml` has no `ports` section for the app on purpose; the front proxy joins the same internal network as the only path in.

The v0.2.0 release publishes the container image to `ghcr.io/graynb25/marquee-self-hosted` with tags `0.2.0`, `0.2`, `0` and `latest` for `linux/amd64`; no tar asset is attached to v0.2.0. The earlier v0.1.0 release carried a `linux-amd64` image tar. The v0.1.0 compose smoke used a proxy stand-in (a curl container on the same internal network), not a real front proxy, and only `linux/amd64` was built and run. See [docs/RELEASE-V0.2.0.md](docs/RELEASE-V0.2.0.md), [docs/RELEASE-V0.1.0.md](docs/RELEASE-V0.1.0.md) and [docs/CONTAINER-PACKAGING.md](docs/CONTAINER-PACKAGING.md) for build stages, environment variables and the smoke limits.

## Docs

- [Architecture](ARCHITECTURE.md): the axum server, the Svelte frontend, the front proxy, data model and deployment.
- [Contributing](CONTRIBUTING.md): setup, checks, style, commits and legal policy.
- [Security](SECURITY.md): the front proxy trust boundary, secret handling, tenancy and the extension policy.
- [Privacy](PRIVACY.md): what a deployment stores, per-user scoping and deletion.
- [Changelog](CHANGELOG.md): the 0.1.0 release and later changes.
- [Code of Conduct](CODE_OF_CONDUCT.md): expected behaviour and enforcement.
- [Third-party notices](THIRD-PARTY-NOTICES.md): the Rust and npm dependencies, fonts and runtime tools.
- [Product Charter](docs/PRODUCT-CHARTER.md): product goal and approved decisions.
- [Identity and trust](docs/IDENTITY-TRUST.md): the Remote-User identity contract.
- [Per-user scoping](docs/PER-USER-SCOPING.md): users, tenants and the scoped data module.
- [Container packaging](docs/CONTAINER-PACKAGING.md): the image, data volume, environment variables and front proxy.
- [Release v0.2.0](docs/RELEASE-V0.2.0.md): the release record, image digest, verification and limits.
- [Release v0.1.0](docs/RELEASE-V0.1.0.md): the earlier release record and its limits.
- [Staging and release images](docs/STAGING.md): the GHCR images, the staging deploy webhook and its setup.

## License

MIT. See [LICENSE](LICENSE).

