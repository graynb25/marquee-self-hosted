# Container packaging

Marquee Self-Hosted is a separate self-hosted, multi-user product for a homelab. It is not a refactor of the Marquee desktop app. This document records slice 10, container packaging, in plain words: the multi-stage image, the build context ignore list, the example compose file, the data volume, the environment variables, the front proxy requirement, why the app port is not published, and the verification that was actually run.

No secret value, credential, token or personal server address is recorded in this document. Deployment secrets are supplied through environment variables at run time only.

## Files in this slice

- `Dockerfile`: the multi-stage image.
- `.dockerignore`: what stays out of the build context.
- `compose.example.yaml`: an example deployment with names only.
- `docs/CONTAINER-PACKAGING.md`: this document.

## Image build steps

The image has three stages, all built from public base images.

1. Frontend stage (`node:22-bookworm-slim` as `frontend`).
   - Corepack enables the pnpm version declared by `packageManager` in `package.json`.
   - `pnpm install --frozen-lockfile` installs the locked Node dependencies.
   - The frontend source, `public`, the build configuration and `VERSION` are copied in.
   - `pnpm build` runs the production build (`tsc --noEmit && vite build`) and produces `dist`.
2. Server stage (`rust:1-bookworm` as `server`).
   - The sibling Cargo manifest and lock file, the server source, the migrations and the root `extensions` folder are copied in. The crate embeds extension files at compile time, so the folder is required.
   - `cargo build --release --locked --manifest-path src-tauri/Cargo.toml` builds the headless server binary.
3. Runtime stage (`debian:bookworm-slim` as `runtime`).
   - Only `ca-certificates` is installed.
   - A non-root user `marquee` (uid 10001, gid 10001) owns `/data`.
   - The built frontend goes to `/app/dist` and the binary to `/usr/local/bin/marquee-self-hosted-server`.
   - The entrypoint is the server binary, `/data` is declared as a volume, and the runtime defaults below are set.

No secret, credential, token or personal server address is copied into any stage or layer.

## Data volume contents

One volume is mounted at `/data`. It holds all state that must survive a container replacement:

- `marquee.db`: the SQLite database, plus its `-wal` and `-shm` files while it is open.
- `image-cache/`: cached images.
- `marquee-secret-store.json`: the encrypted secret store, unless `MARQUEE_SECRET_STORE_PATH` points elsewhere.
- `marquee-secret-store.json.tmp`: a temporary file that can appear while the store is written.

Back the volume up as one unit. The secret store is only readable with the same `APP_SECRET_KEY` that wrote it.

## Environment variables

The server reads these names. Values are deployment input and are never written into this repository.

| Name | What it does | Default |
| --- | --- | --- |
| `MARQUEE_BIND_ADDR` | Listen address for the HTTP server. | `127.0.0.1:8787`; the image sets `0.0.0.0:8787` so the front proxy on the private container network can reach it. |
| `MARQUEE_DATA_DIR` | Data folder for the database, image cache and secret store. | `data`; the image sets `/data`. |
| `MARQUEE_DIST_DIR` | Folder holding the built frontend with `index.html`. | Nearby `dist` folders are tried; the image sets `/app/dist`. |
| `FRONT_PROXY_SHARED_SECRET` | Shared proof secret exchanged with the front proxy. | None. Without it every request is rejected. |
| `APP_SECRET_KEY` | Deployment key for encrypted secret storage. | None. Without it encrypted secret writes fail closed. |
| `MARQUEE_SECRET_STORE_PATH` | Optional override for the secret store file. | `<data folder>/marquee-secret-store.json`. |
| `MARQUEE_TMDB_API_KEY` | TMDB key for everyone who has not saved their own. A key the owner saves in Settings comes first. | None. A malformed key stops startup. |
| `RUST_LOG` | Rust log filter for the server runtime. | Optional; the server falls back to `marquee_self_hosted_lib=info`. |
| `MARQUEE_PROFILING` | Opt-in profiling mode. Its options, including the metrics-only listener `MARQUEE_METRICS_BIND_ADDR`, are in [Profiling](PROFILING.md). | Off. |

`compose.example.yaml` lists `APP_SECRET_KEY`, `FRONT_PROXY_SHARED_SECRET` and `RUST_LOG` as names only. Compose takes their values from the host environment or an untracked env file.

## Front proxy requirement

One front proxy does sign in. On every request it must send:

- the proof header `x-marquee-proxy-proof` with the value of `FRONT_PROXY_SHARED_SECRET`, and
- the identity header `Remote-User` with the signed-in subject.

The app checks the proof first and then the subject. A request with no proof, a wrong proof, no subject or a blank subject is rejected with HTTP 401. This covers the invoke endpoint, `/healthz` and static files alike. The identity header is never trusted on its own. The proxy also supplies the sign in, so the app itself has no session or login page.

## Why the app port is not published

Publishing the app port to the host would create a path into the app that is not the front proxy sign in path. The proof secret is shared with the proxy, so anything that can reach the port and knows or guesses that secret could act as the proxy. The example compose file therefore has no `ports` section for the app. The app joins an internal network, and the front proxy is the only other member, so the proxy is the only path to it.

## Healthcheck

The example compose file adds no healthcheck. `/healthz` sits behind the proof middleware, so a healthcheck would need the shared secret, and a secret value must not be written into the compose file. A plain TCP check would only prove the socket is open, not that the proxy path works, and could report healthy while every request is rejected. The absence is deliberate, not an oversight.

## Verification actually run

Run in this session on 2026-12-10 from the sibling repository root, on Windows with Docker Desktop.

Engine check:

- `docker --version`: Docker version 29.9.1, build dfc520d.
- `docker info` first failed with "failed to connect to the docker API at npipe:////./pipe/dockerDesktopLinuxEngine" because the daemon was not running. Docker Desktop was started in this session, then `docker info --format '{{.ServerVersion}}'` returned 29.9.1 and `docker version --format '{{.Server.Os}}/{{.Server.Arch}}'` returned `linux/amd64`.
- `podman --version`: not installed (the command was not recognized).

Image build:

- `docker build -t marquee-self-hosted:slice10 .`: exit code 0. All three stages ran: `pnpm install --frozen-lockfile` and `pnpm build` in the frontend stage, `cargo build --release --locked --manifest-path src-tauri/Cargo.toml` in the server stage (finished in 3m 31s), and the runtime stage export. The resulting image is `marquee-self-hosted:slice10`, 147MB.
- `docker image inspect marquee-self-hosted:slice10 --format '{{json .Config.Env}}'`: only `PATH`, `MARQUEE_BIND_ADDR=0.0.0.0:8787`, `MARQUEE_DATA_DIR=/data` and `MARQUEE_DIST_DIR=/app/dist`. No secret value is in the image configuration.

Compose check:

- `docker compose -f compose.example.yaml config`: exit code 0. The resolved configuration has no `ports` entry for the app, the `marquee-data` named volume mounted at `/data`, and the `front-proxy` network with `internal: true`. The three environment entries resolve to null because the example supplies names only.

Container smoke (ephemeral secret values were generated in the session and are not recorded; the commands below use environment variable names only):

```powershell
$env:APP_SECRET_KEY = <ephemeral value>
$env:FRONT_PROXY_SHARED_SECRET = <ephemeral value>
docker network create --internal marquee-slice10-net
docker volume create marquee-slice10-data
docker run -d --name marquee-slice10 --network marquee-slice10-net -v marquee-slice10-data:/data -e APP_SECRET_KEY -e FRONT_PROXY_SHARED_SECRET marquee-self-hosted:slice10
docker exec marquee-slice10 ls -la /data
docker exec marquee-slice10 id
docker port marquee-slice10
docker run --rm --network marquee-slice10-net curlimages/curl -s -o /dev/null -w '%{http_code}' http://marquee-slice10:8787/healthz
docker run --rm --network marquee-slice10-net curlimages/curl -s -o /dev/null -w '%{http_code}' http://marquee-slice10:8787/
docker run --rm --network marquee-slice10-net curlimages/curl -s -o /dev/null -w '%{http_code}' -H "x-marquee-proxy-proof: $env:FRONT_PROXY_SHARED_SECRET" -H 'remote-user: smoke' http://marquee-slice10:8787/healthz
docker run --rm --network marquee-slice10-net curlimages/curl -s -H "x-marquee-proxy-proof: $env:FRONT_PROXY_SHARED_SECRET" -H 'remote-user: smoke' http://marquee-slice10:8787/
docker rm -f marquee-slice10
docker volume rm marquee-slice10-data
docker network rm marquee-slice10-net
```

Results:

- Container status: `running`.
- `/data` inside the named volume was created and owned by `marquee` (uid 10001): `image-cache/`, `marquee.db`, `marquee.db-shm` and `marquee.db-wal`. `id` returned `uid=10001(marquee) gid=10001(marquee)`.
- `docker port marquee-slice10`: no output, so no port is published.
- `/healthz` without proof: HTTP 401.
- `/` without proof: HTTP 401.
- `/healthz` with the proof header and a `Remote-User` subject: HTTP 200.
- `/` with the proof header and a `Remote-User` subject: HTTP 200, with `<title>Marquee Self-Hosted</title>`.
- The smoke container, volume and network were removed afterwards. The built image stays local and was not pushed.

## What was not verified

- No front proxy container was run, so the proxy to app hop was checked with a curl container on the same network, not with a real proxy.
- Only `linux/amd64` was built and run. No other platform was checked.
- Podman was not available, so only Docker was used.
- No release, tag or push was made.
