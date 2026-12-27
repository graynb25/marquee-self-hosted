# Outbound access

Marquee makes requests on behalf of its users: TMDB, artwork, extension packs, Stremio addons, Jellyfin and Plex. Several of those addresses are typed by a user or supplied by a pack. On a desktop that is the user's own network. On a shared server it is the host's network, and the user may have no other access to it.

The rule: **the host decides which private servers Marquee may reach, and users decide who they sign in as.**

## What is allowed

| Destination | Who can reach it |
| --- | --- |
| Public addresses | Everything. |
| A private address in `MARQUEE_PRIVATE_SERVERS` | Media server connections only, on the listed port. |
| Any other private address | Nothing. |

Private means loopback, RFC 1918, link-local, carrier-grade NAT (which Tailscale uses), unique local IPv6 and the other non-public ranges.

## Settings

`MARQUEE_PRIVATE_SERVERS` is a comma separated list of `host:port`:

```yaml
environment:
  - MARQUEE_PRIVATE_SERVERS=jellyfin:8096,192.168.1.50:32400
```

- A name, such as a container name, matches that name exactly.
- An address matches the address, and any name that resolves to it. Use this for Plex, whose `plex.direct` names resolve to the server's LAN address.
- Wildcards and ranges are not accepted. A bad entry stops the server at startup.

A media server with a public address, such as one behind a reverse proxy with a real certificate, needs no entry.

`MARQUEE_MEDIA_SERVER_CA_FILE` is a PEM file with extra certificate authorities. They are trusted for media servers only, so an internal CA cannot vouch for TMDB or a pack's host. Certificate checks cannot be turned off.

## How it is enforced

`src-tauri/src/outbound.rs` builds every HTTP client. Its DNS resolver checks the addresses the connection is about to use, so a public name that points at a private address is refused, and a name cannot change between the check and the connection. Literal addresses skip DNS, so they are checked when the media server client is built, and by the pack and addon URL rules. `clippy.toml` fails the build when a client is made anywhere else.

## Adding a second layer

This check runs inside the app, so it does not contain a compromised app process. To cover that, give the app only an internal network and a forward proxy that refuses private destinations. Marquee honours `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY`. With a proxy, names are resolved by the proxy, so it must apply the rule to them. A listed private server then has to be allowed in both places, or put in `NO_PROXY` on a network the app shares with it.
