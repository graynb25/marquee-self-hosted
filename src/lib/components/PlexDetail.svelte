<script lang="ts">
  import { onMount } from "svelte";
  import {
    apiErrorCode,
    describeApiError,
    mediaServerBrowse,
    type MediaItem,
  } from "../api";
  import { formatEpisodeCode, pluralize } from "../format";
  import { hasBackend } from "../ipc";
  import { runtimeLabel } from "../jellyfin";
  import { mediaDemoNotice } from "../media-demo";
  import { watchPath } from "../player/sources";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import Artwork from "./Artwork.svelte";
  import AttributionFooter from "./AttributionFooter.svelte";
  import DataNotice from "./DataNotice.svelte";
  import Icon from "./Icon.svelte";
  import NotFound from "./NotFound.svelte";

  let {
    serverId,
    itemId,
  }: {
    serverId: string;
    itemId: string;
  } = $props();

  let status = $state<"loading" | "ready" | "error" | "missing" | "setup">("loading");
  let item = $state<MediaItem | null>(null);
  let episodes = $state<MediaItem[]>([]);
  let error = $state("");
  let selectedSeason = $state(0);
  let seq = 0;

  const backend = hasBackend();
  const demoNotice = mediaDemoNotice("plex", "detail", backend);
  const isSeries = $derived(item?.kind === "series");
  const seasons = $derived.by(() => {
    const values = episodes
      .map((episode) => episode.season)
      .filter((season): season is number => season !== null);
    return [...new Set(values)].sort((left, right) => left - right);
  });
  const seasonEpisodes = $derived(
    episodes.filter((episode) => episode.season === selectedSeason),
  );
  const server = $derived(
    app.mediaServers.find(
      (entry) => entry.kind === "plex" && entry.id === serverId,
    ) ?? app.plexServer,
  );
  const bannerUrl = $derived(item?.backdropUrl ?? "");
  const posterUrl = $derived(item?.posterUrl ?? "");
  const nextEpisode = $derived(
    episodes.find((episode) => (episode.playedPercent ?? 0) < 99) ??
      episodes[0] ??
      null,
  );
  const playTarget = $derived(
    item?.kind === "series" ? nextEpisode : (item ?? null),
  );
  const resumePlayback = $derived(
    (item?.kind === "movie" || item?.kind === "episode") &&
      (item?.playedPercent ?? 0) > 0 &&
      (item?.playedPercent ?? 0) < 99,
  );
  const libraryCounts = $derived.by(() => {
    if (!server) return "";
    const parts: string[] = [];
    if (server.movieLibraries !== null) {
      parts.push(
        `${server.movieLibraries} ${server.movieLibraries === 1 ? "movie library" : "movie libraries"}`,
      );
    }
    if (server.showLibraries !== null) {
      parts.push(
        `${server.showLibraries} ${server.showLibraries === 1 ? "show library" : "show libraries"}`,
      );
    }
    return parts.join(" · ");
  });

  onMount(async () => {
    await app.initRuntime();
    if (!app.plexConnected) {
      status = "setup";
      return;
    }
    void load();
  });

  async function load(): Promise<void> {
    const current = ++seq;
    status = "loading";
    error = "";
    try {
      let nextPage = 1;
      let parent: MediaItem | null = null;
      const collected: MediaItem[] = [];
      while (nextPage <= 25) {
        const payload = await mediaServerBrowse({
          serverId,
          parentId: itemId,
          page: nextPage,
          perPage: 100,
        });
        if (current !== seq) return;
        if (!payload.parent) {
          status = "missing";
          return;
        }
        parent = payload.parent;
        collected.push(
          ...payload.items.filter((entry) => entry.kind === "episode"),
        );
        if (!payload.hasNext) break;
        nextPage += 1;
      }
      if (!parent) {
        status = "missing";
        return;
      }
      item = parent;
      episodes = collected;
      const earliest = collected
        .map((episode) => episode.season)
        .filter((season): season is number => season !== null)
        .sort((left, right) => left - right)[0];
      selectedSeason = earliest ?? 0;
      status = "ready";
    } catch (caught) {
      if (current !== seq) return;
      if (apiErrorCode(caught) === "NOT_FOUND") {
        status = "missing";
        return;
      }
      error = describeApiError(caught);
      status = "error";
    }
  }

  function retry(): void {
    void load();
  }

  function openSettings(): void {
    router.navigate("/settings");
  }

  function play(target: MediaItem | null): void {
    if (!target) return;
    router.navigate(watchPath(target.id));
  }
</script>

{#if status === "ready" && item}
  <article class="detail-page">
    <div class="banner">
      <Artwork
        src={bannerUrl}
        alt=""
        title={item.title}
        accent="#6b4a12"
        loading="eager"
        objectPosition="center 32%"
        showFallbackTitle={false}
      />
      <div class="banner-scrim" aria-hidden="true"></div>
    </div>

    <div class="detail">
      <header class="top">
        <div class="poster">
          <Artwork
            src={posterUrl}
            alt={`${item.title} poster`}
            title={item.title}
            accent="#6b4a12"
            loading="eager"
          />
        </div>

        <div class="title-block">
          <p class="eyebrow">
            Plex · {server?.name ?? "Your server"} · {item.year ?? "Year TBA"}
          </p>
          <h1>{item.title}</h1>
          <div class="meta">
            <span class="num">Plex</span>
            <span class="sep" aria-hidden="true">·</span>
            <span class="num">
              {#if isSeries}
                {seasons.length} {pluralize(seasons.length, "season", "seasons")} · {episodes.length} episodes
              {:else}
                {runtimeLabel(item.runtimeSec) || "Runtime TBA"}
              {/if}
            </span>
            <span class="pill">Local server</span>
          </div>

          <div class="actions">
            <button
              class="button-paper"
              onclick={() => play(playTarget)}
              disabled={!playTarget}
              aria-describedby="plex-playback-note"
            >
              <Icon name="play" size={17} />
              <span>
                {#if resumePlayback}
                  Resume
                {:else if isSeries}
                  Play next episode
                {:else}
                  Play
                {/if}
              </span>
            </button>
            <button class="button-line" onclick={openSettings}>
              <Icon name="settings" size={15} />
              Manage server
            </button>
          </div>
          <p class="deferred" id="plex-playback-note">
            {#if demoNotice}
              {demoNotice.playbackNote}
            {:else}
              Streams through Marquee. Progress reports to Plex.
            {/if}
          </p>
        </div>
      </header>

      {#if demoNotice}
        <div class="notice-wrap">
          <DataNotice
            title={demoNotice.title}
            body={demoNotice.body}
            tone="info"
          />
        </div>
      {/if}

      <div class="cols">
        <div class="left">
          <section aria-labelledby="plex-story">
            <h2 class="sec" id="plex-story">Story</h2>
            <p class="synopsis">
              {item.overview || "This item has no overview on the server yet."}
            </p>
            <div class="credits">
              <div>
                <b>Source</b>
                <span>{server?.name ?? "Plex"}</span>
              </div>
              <div>
                <b>Server</b>
                <span>{server?.baseUrl ?? "Local network"}</span>
              </div>
              <div>
                <b>Kind</b>
                <span>{isSeries ? "Series" : "Film"}</span>
              </div>
            </div>
          </section>

          {#if isSeries}
            <section id="episodes" class="episodes" aria-labelledby="plex-episodes">
              <h2 class="sec" id="plex-episodes">Episodes</h2>
              {#if seasons.length > 0}
                <p class="sec-sub">
                  {episodes.length} episodes on this server. Watched state comes
                  from Plex.
                </p>
                <div class="seasons" role="group" aria-label="Season">
                  {#each seasons as season (season)}
                    <button
                      aria-pressed={selectedSeason === season}
                      onclick={() => {
                        selectedSeason = season;
                      }}
                    >
                      S{season}
                    </button>
                  {/each}
                </div>
                <div class="episode-list">
                  {#each seasonEpisodes as episode (episode.id)}
                    <div class="episode">
                      <span class="still">
                        <Artwork
                          src={episode.backdropUrl ?? bannerUrl}
                          alt=""
                          title={episode.title}
                          accent="#6b4a12"
                          objectPosition="center 42%"
                        />
                        <span class="ep-code num">
                          {formatEpisodeCode(episode.season ?? 0, episode.episode ?? 0)}
                        </span>
                      </span>
                      <span class="ep-copy">
                        <span class="ep-title">{episode.title}</span>
                        <span class="ep-meta num">
                          {runtimeLabel(episode.runtimeSec) || "Runtime TBA"}
                          {#if episode.playedPercent !== null && episode.playedPercent >= 99}
                            · Watched
                          {:else if (episode.playedPercent ?? 0) > 0}
                            · {Math.round(episode.playedPercent ?? 0)}% watched
                          {/if}
                        </span>
                      </span>
                      <button
                        class="ep-play"
                        onclick={() => play(episode)}
                        aria-label={`Play ${formatEpisodeCode(episode.season ?? 0, episode.episode ?? 0)} ${episode.title}`}
                        title={(episode.playedPercent ?? 0) > 0 ? "Resume" : "Play"}
                      >
                        <Icon name="play" size={16} />
                      </button>
                    </div>
                  {/each}
                </div>
              {:else}
                <div class="episode-empty">
                  <span class="empty-icon"><Icon name="info" size={20} /></span>
                  <div>
                    <h3>No episodes indexed</h3>
                    <p>
                      The server did not return an episode list for this series.
                      Check the Plex library metadata and refresh.
                    </p>
                  </div>
                </div>
              {/if}
            </section>
          {/if}

          <section class="watch" aria-labelledby="plex-source">
            <h2 class="sec" id="plex-source">Where to watch</h2>
            <div class="server-panel">
              <div class="server-head">
                <span class="server-mark">Plex</span>
                <span class="server-name">{server?.name ?? "Your server"}</span>
              </div>
              <p>
                This title lives on your own Plex server. Marquee plays a
                browser-compatible direct stream through the Marquee server's
                media route. Other files use a Plex HLS transcode through the
                same route, and position and pause state still report to Plex.
              </p>
              <div class="server-actions">
                <button class="button-line" onclick={openSettings}>
                  <Icon name="settings" size={15} />
                  Manage server
                </button>
                <button class="button-line" onclick={retry}>
                  <Icon name="refresh" size={15} />
                  Refresh metadata
                </button>
              </div>
            </div>
          </section>
        </div>

        <aside class="right" aria-label="Item facts">
          <section class="fact-panel">
            <h2>Details</h2>
            <div class="fact"><span>Server</span><span>{server?.name ?? "Plex"}</span></div>
            <div class="fact"><span>Version</span><span class="num">{server?.version ?? "Unknown"}</span></div>
            <div class="fact"><span>Libraries</span><span class="num">{libraryCounts || "Unknown"}</span></div>
            <div class="fact">
              <span>{isSeries ? "Seasons" : "Runtime"}</span>
              <span class="num">
                {#if isSeries}
                  {seasons.length}
                {:else}
                  {runtimeLabel(item.runtimeSec) || "TBA"}
                {/if}
              </span>
            </div>
            <div class="fact"><span>Item key</span><span class="mono">{item.itemId}</span></div>
            <div class="fact"><span>Playback</span><span>Marquee player</span></div>
          </section>

          <section class="fact-panel">
            <h2>Token handling</h2>
            <p class="fact-note">
              The Plex token stays in Windows Credential Manager. It is sent only
              in the X-Plex-Token header and never in a URL, the database or a
              log line.
            </p>
          </section>
        </aside>
      </div>

      <AttributionFooter flush />
    </div>
  </article>
{:else if status === "setup"}
  <div class="page">
    <DataNotice
      title="Plex is not connected"
      body="Add a Plex server in Settings before opening an item. Marquee never shows a cached item as live when the server connection is missing."
      actionLabel="Open Settings"
      onAction={openSettings}
      secondaryLabel="Back to Home"
      onSecondary={() => router.navigate("/home")}
      tone="info"
    />
  </div>
{:else if status === "missing"}
  <NotFound
    message="That Plex item is not on the reel."
    detail="The server did not return this item. Refresh the library or open the server again from the sidebar."
  />
{:else if status === "error"}
  <div class="page">
    <DataNotice
      title="Plex could not load this item"
      body={error}
      actionLabel="Try again"
      onAction={retry}
      secondaryLabel="Manage server"
      onSecondary={openSettings}
      tone="warning"
    />
  </div>
{:else}
  <div class="page detail-loading">
    <p class="eyebrow">Plex</p>
    <h1 class="page-title">Loading...</h1>
    <p class="loading-note" role="status">
      Reading the item and its episodes from your server.
    </p>
    <span class="loading-bar" aria-hidden="true"><i></i></span>
  </div>
{/if}

<style>
  .detail-page {
    --fallback-size: 56px;
  }

  .banner {
    position: relative;
    height: 300px;
    overflow: hidden;
    background: var(--raised);
  }

  .banner-scrim {
    position: absolute;
    inset: 0;
    background:
      linear-gradient(0deg, var(--bg) 2%, rgb(12 9 6 / 0.55) 45%, rgb(12 9 6 / 0.18) 100%),
      linear-gradient(90deg, rgb(8 5 2 / 0.35), transparent 60%);
  }

  .detail {
    position: relative;
    z-index: 2;
    margin-top: -118px;
    padding: 0 24px;
  }

  .top {
    display: flex;
    gap: 26px;
    align-items: flex-end;
  }

  .poster {
    flex: none;
    width: 196px;
    aspect-ratio: 2 / 3;
    overflow: hidden;
    border: 1px solid var(--line-strong);
    border-radius: var(--radius-art);
    background: linear-gradient(160deg, #6b4a12, #1c1409);
    --fallback-size: 18px;
  }

  .title-block {
    flex: 1;
    min-width: 0;
    padding-bottom: 4px;
  }

  .eyebrow {
    color: var(--ink-2);
    text-transform: uppercase;
  }

  h1 {
    margin: 8px 0;
    font-family: var(--font-display);
    font-size: 56px;
    font-weight: 600;
    line-height: 1.02;
    letter-spacing: 0.005em;
    text-wrap: balance;
  }

  .meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 9px;
    color: var(--ink-2);
    font-size: 13px;
  }

  .sep {
    color: var(--muted);
  }

  .pill {
    padding: 1px 6px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    font-size: 11px;
    font-weight: 600;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    align-items: center;
    margin-top: 16px;
  }

  .button-paper:disabled {
    cursor: not-allowed;
    opacity: 0.55;
    transform: none;
  }

  .deferred {
    margin-top: 9px;
    color: var(--muted);
    font-size: 13px;
  }

  .notice-wrap {
    margin-top: 22px;
  }

  .cols {
    display: flex;
    gap: 28px;
    align-items: flex-start;
    margin-top: 26px;
  }

  .left {
    flex: 1;
    min-width: 0;
  }

  .sec {
    margin: 26px 0 4px;
    font-family: var(--font-display);
    font-size: 24px;
    font-weight: 600;
    line-height: 1.2;
  }

  .sec-sub {
    margin-bottom: 14px;
    color: var(--muted);
    font-size: 13px;
  }

  .synopsis {
    max-width: 640px;
    color: var(--ink-2);
    font-size: 15px;
    line-height: 1.65;
  }

  .credits {
    display: flex;
    flex-wrap: wrap;
    gap: 22px 28px;
    margin-top: 14px;
    color: var(--muted);
    font-size: 13px;
  }

  .credits b {
    display: block;
    margin-bottom: 2px;
    color: var(--ink-2);
    font-weight: 600;
  }

  .episodes,
  .watch {
    scroll-margin-top: 64px;
  }

  .seasons {
    display: flex;
    gap: 8px;
    margin-bottom: 10px;
  }

  .seasons button {
    padding: 6px 14px;
    border: 1px solid var(--line);
    border-radius: 8px;
    color: var(--muted);
    font-size: 13px;
    font-weight: 600;
    transition:
      border-color 150ms ease-out,
      color 150ms ease-out;
  }

  .seasons button:hover,
  .seasons button[aria-pressed="true"] {
    border-color: var(--ink-2);
    color: var(--ink);
  }

  .episode-list {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .episode {
    display: flex;
    gap: 14px;
    align-items: center;
    padding: 10px;
    border: 1px solid transparent;
    border-radius: 12px;
  }

  .episode:hover {
    border-color: var(--line);
    background: rgb(247 239 227 / 0.035);
  }

  .still {
    position: relative;
    flex: none;
    width: 150px;
    aspect-ratio: 16 / 9;
    overflow: hidden;
    border-radius: var(--radius-art);
    background: linear-gradient(135deg, #6b4a12, #1c1409);
    --fallback-size: 13px;
  }

  .ep-code {
    position: absolute;
    bottom: 5px;
    left: 6px;
    padding: 2px 7px;
    border-radius: 6px;
    background: rgb(8 5 2 / 0.78);
    color: var(--ink);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.06em;
  }

  .ep-copy {
    display: flex;
    flex: 1;
    flex-direction: column;
    min-width: 0;
  }

  .ep-title {
    overflow: hidden;
    color: var(--ink);
    font-size: 15px;
    font-weight: 600;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .ep-meta {
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
  }

  .ep-play {
    display: grid;
    flex: none;
    place-items: center;
    width: 38px;
    height: 38px;
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--ink-2);
    transition:
      background-color 150ms ease-out,
      border-color 150ms ease-out,
      color 150ms ease-out;
  }

  .ep-play:hover {
    border-color: var(--line-bright);
    background: rgb(247 239 227 / 0.08);
    color: var(--ink);
  }

  .ep-play :global(svg) {
    margin-left: 2px;
  }

  .episode-empty {
    display: flex;
    gap: 14px;
    padding: 18px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--panel);
  }

  .empty-icon {
    display: grid;
    flex: none;
    place-items: center;
    width: 42px;
    height: 42px;
    border: 1px solid var(--line-strong);
    border-radius: 50%;
    color: var(--ink-2);
  }

  .episode-empty h3 {
    font-size: 15px;
    font-weight: 600;
  }

  .episode-empty p {
    max-width: 540px;
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .server-panel {
    max-width: 640px;
    padding: 18px 20px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background:
      radial-gradient(90% 120% at 8% 0%, rgb(229 160 13 / 0.09), transparent 62%),
      var(--panel);
  }

  .server-head {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .server-mark {
    padding: 3px 8px;
    border: 1px solid rgb(229 160 13 / 0.42);
    border-radius: 20px;
    color: #f0c46a;
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .server-name {
    color: var(--muted);
    font-size: 13px;
    font-weight: 600;
  }

  .server-panel p {
    margin-top: 10px;
    color: var(--ink-2);
    font-size: 14px;
    line-height: 1.6;
  }

  .server-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    margin-top: 14px;
  }

  .right {
    flex: none;
    width: 300px;
  }

  .fact-panel {
    margin-bottom: 16px;
    padding: 16px 18px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--panel);
  }

  .fact-panel h2 {
    margin-bottom: 10px;
    color: var(--muted);
    font-family: var(--font-ui);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.14em;
  }

  .fact {
    display: flex;
    justify-content: space-between;
    gap: 14px;
    padding: 7px 0;
    border-bottom: 1px solid var(--line);
    font-size: 13px;
  }

  .fact:last-child {
    border-bottom: 0;
  }

  .fact span:first-child {
    color: var(--muted);
  }

  .fact span:last-child {
    text-align: right;
  }

  .mono {
    overflow: hidden;
    max-width: 160px;
    font-family: ui-monospace, SFMono-Regular, Consolas, monospace;
    font-size: 11px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .fact-note {
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .detail-loading {
    padding-top: 48px;
  }

  .loading-note {
    margin-top: 8px;
    color: var(--muted);
    font-size: 13px;
  }

  .loading-bar {
    display: block;
    width: min(520px, 100%);
    height: 3px;
    margin-top: 20px;
    overflow: hidden;
    border-radius: 3px;
    background: rgb(247 239 227 / 0.14);
  }

  .loading-bar i {
    display: block;
    width: 40%;
    height: 100%;
    border-radius: 3px;
    background: var(--ember);
    animation: slide 1.1s ease-in-out infinite alternate;
  }

  @keyframes slide {
    from {
      transform: translateX(-60%);
    }
    to {
      transform: translateX(210%);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .loading-bar i {
      animation: none;
      width: 100%;
      opacity: 0.55;
    }
  }

  @media (max-width: 1240px) {
    .right {
      width: 260px;
    }

    h1 {
      font-size: 48px;
    }
  }
</style>
