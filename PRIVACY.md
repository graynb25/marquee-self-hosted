# Privacy

Marquee Self-Hosted is self-hosted software. It runs on hardware the operator
controls, and there is no Marquee cloud, telemetry, ad SDK or analytics service.
The operator of a deployment decides how long its data is kept and who can
reach it.

## Who is who

- The operator runs the server and the front proxy and controls the data
  volume.
- Each user signs in through the front proxy. The app stores a stable subject
  key, a role and tenant membership. It does not store an email address or a
  password.
- A user with the owner role can change roles on the server console. The web
  surface does not let one tenant read another tenant's library or history.

## What the server stores

In the SQLite database on the data volume:

- User, tenant and membership rows.
- Per-user settings, including region and source choices.
- Library status, ratings, notes, favourites and My List.
- Playback positions, watched marks and history.
- Media server connections and cached library items.
- Extension code, extension storage and extension logs.
- Cached metadata and the image cache.

In the encrypted secret store on the same volume:

- Each user's TMDB key, and an optional server-wide TMDB key saved by the
  owner. A host-wide TMDB key set with `MARQUEE_TMDB_API_KEY` stays in the
  host environment and is not written to the store by the server.
- Media server and Stremio credentials, namespaced by tenant.

Shared catalog metadata is not tenant-owned and is stored once for the whole
deployment. Library, progress, history and credentials are scoped to a tenant.

## Network calls

The server makes requests only for features a user uses:

- TMDB for metadata, artwork, search, discover and watch-provider data. The
  key sent is the first that exists in this order: the user's own key, then an
  optional server key saved by the owner, then a host key set by the operator
  with `MARQUEE_TMDB_API_KEY`. A saved key that cannot be used does not fall
  through to the next one.
- Jellyfin or Plex on the server a user adds, for library browsing, images,
  playback and progress.
- Stremio addon and source hosts a user installs, for catalogs and streams.
- Internet Archive for the built-in public-domain film and its artwork.
- Official service pages when a user chooses **Open** or **Search**. Those
  pages open in the browser and are governed by that service.
- GitHub only if a deployment checks for updates. Nothing is uploaded.

Provider links may include a title search term. The server does not send a
user's library, history or watch progress to TMDB, JustWatch or a streaming
service.

## Logs and diagnostics

Logs are local to the deployment and redacted. They never contain
Authorization headers, cookies, tokens or response bodies with credentials.
Error messages are typed and do not include row contents, URLs, cookies or
secret values.

## Data you can delete

The operator controls the data volume. Deleting a deployment or its volume
removes the database, the image cache and the secret store. Backups are files
the operator creates and controls. A user who wants their rows removed asks the
operator, because the app has no self-service account deletion.

## Third parties

- TMDB: metadata and availability. https://www.themoviedb.org/privacy-policy
- JustWatch: availability data through TMDB. https://www.justwatch.com/us/privacy-policy
- Jellyfin: your server, your policy. https://jellyfin.org
- Plex: your server, your policy. https://www.plex.tv
- Stremio addons: each addon's own policy.
- Internet Archive: public-domain media. https://archive.org/about/terms.php
- Streaming services you open are governed by their own privacy policies.

## Contact

Use the repository security advisory channel for a privacy issue that includes
sensitive details.
