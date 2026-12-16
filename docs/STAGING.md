# Staging and release images

`staging` is the deployment branch for the home lab. `main` remains the release branch.

## Staging image

A push to `staging`, or a manual `deploy-staging` run, builds the `Dockerfile` and pushes:

- `ghcr.io/graynb25/marquee-self-hosted:staging`
- `ghcr.io/graynb25/marquee-self-hosted:staging-<sha>`

The workflow refuses to run from any other branch. It calls the deploy webhook only when the `staging` environment has a webhook URL.

### Repository setup

Create an environment named `staging` under **Settings > Environments** and add two environment secrets:

- `STAGING_DEPLOY_WEBHOOK_URL`: the HTTPS endpoint on the staging host.
- `STAGING_DEPLOY_TOKEN`: the Bearer token that endpoint expects.

Optionally limit **Deployment branches and tags** to `staging`.

The GHCR package must be public, or the staging host has to log in to `ghcr.io` with a token that has `read:packages`.

### Webhook contract

```http
POST <STAGING_DEPLOY_WEBHOOK_URL>
Authorization: Bearer <STAGING_DEPLOY_TOKEN>
Content-Type: application/json

{"ref":"staging","sha":"<commit>","image":"ghcr.io/graynb25/marquee-self-hosted:staging"}
```

The endpoint verifies the token, pulls the image, recreates the containers and returns 2xx.

To check that the app is up, send a request without `Remote-User` and expect 401. A request that carries a subject creates that user, and on an empty install the first subject becomes the owner, so health checks must not send one.

## Release image

Publishing a GitHub release runs `docker-release.yml`. It checks that the tag is on `main` and matches `VERSION`, then pushes `ghcr.io/graynb25/marquee-self-hosted:<version>`. When the release is the current version on `main` and not a prerelease, it also pushes `<major>.<minor>`, `<major>` and `latest`.

To publish a tag whose release predates the workflow, such as `v0.1.0`, run `docker-release` by hand with `release_tag`.
