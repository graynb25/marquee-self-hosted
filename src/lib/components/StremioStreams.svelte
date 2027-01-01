<script lang="ts">
  import {
    describeApiError,
    isOfflineError,
    setPendingStremioSelection,
    stremioAddonStreams,
    type StremioStreamItem,
    type StremioStreamsResult,
  } from "../api";
  import { watchPath } from "../player/sources";
  import { browserTabRequestedNotice } from "../open-tab";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import {
    isStremioHandoff,
    openStremioExternalUrl,
    stremioHasSubtitles,
    stremioQualityLabel,
  } from "../stremio";
  import DataNotice from "./DataNotice.svelte";
  import Icon from "./Icon.svelte";

  let {
    titleId,
    season = null,
    episode = null,
  }: {
    titleId: string;
    season?: number | null;
    episode?: number | null;
  } = $props();

  let status = $state<"loading" | "ready" | "error">("loading");
  let result = $state<StremioStreamsResult | null>(null);
  let error = $state("");
  let offline = $state(false);
  let openingId = $state<string | null>(null);
  let seq = 0;

  const streams = $derived(result?.streams ?? []);
  const playableCount = $derived(streams.filter((item) => item.playable).length);
  const handoffCount = $derived(streams.filter((item) => !item.playable).length);
  const queriedAddons = $derived(result?.queriedAddons ?? []);
  const catalogOnlyAddons = $derived(result?.catalogOnlyAddons ?? []);
  const emptyKind = $derived.by(() => {
    if (streams.length > 0) return null;
    if (queriedAddons.length === 0 && catalogOnlyAddons.length === 0) return "none";
    if (queriedAddons.length === 0) return "catalog";
    return "empty";
  });

  $effect(() => {
    void load(titleId, season, episode);
  });

  async function load(id: string, seasonValue: number | null, episodeValue: number | null): Promise<void> {
    const current = ++seq;
    status = "loading";
    error = "";
    offline = false;
    result = null;
    try {
      const payload = await stremioAddonStreams({
        titleId: id,
        season: seasonValue,
        episode: episodeValue,
      });
      if (current !== seq) return;
      result = payload;
      status = "ready";
    } catch (caught) {
      if (current !== seq) return;
      error = describeApiError(caught);
      offline = isOfflineError(caught);
      status = "error";
    }
  }

  function retry(): void {
    void load(titleId, season, episode);
  }

  function streamKey(item: StremioStreamItem, index: number): string {
    return `${item.addonId}:${item.name}:${item.title}:${index}`;
  }

  function kindLabel(item: StremioStreamItem): string {
    if (item.kind) return item.kind.toUpperCase();
    return item.playable ? "FILE" : "LINK";
  }

  async function openStream(item: StremioStreamItem): Promise<void> {
    const raw = item.externalUrl;
    if (!raw) return;
    openingId = `${item.addonId}:${item.name}`;
    try {
      const opened = await openStremioExternalUrl(item.addonId, raw);
      app.showNotice({
        tone: "info",
        title: "Addon link requested",
        ...browserTabRequestedNotice(opened.displayHost, opened.url),
      });
    } catch (caught) {
      app.showNotice({
        tone: "warning",
        title: "The addon link could not open",
        body: describeApiError(caught),
      });
    } finally {
      openingId = null;
    }
  }

  function playableIndex(item: StremioStreamItem, index: number): number {
    let count = 0;
    for (let at = 0; at < index; at += 1) {
      if (streams[at]?.playable) count += 1;
    }
    return item.playable ? count : 0;
  }

  function playStream(item: StremioStreamItem, index: number): void {
    if (!result || !item.playable) return;
    const streamIndex = playableIndex(item, index);
    setPendingStremioSelection({
      addonId: item.addonId,
      videoId: result.videoId,
      streamIndex,
      titleId,
    });
    router.navigate(watchPath(titleId));
  }
</script>

<div class="stremio-block">
  {#if status === "loading"}
    <p class="stremio-note" role="status">Reading enabled Stremio addons.</p>
    <div class="stremio-loading" aria-hidden="true">
      <span></span><span></span>
    </div>
  {:else if status === "error"}
    <DataNotice
      title={offline ? "You are offline" : "Addon streams could not load"}
      body={error}
      actionLabel="Try again"
      onAction={retry}
    />
  {:else if streams.length === 0}
    <div class="stremio-empty">
      <span class="empty-icon" aria-hidden="true"><Icon name="info" size={18} /></span>
      <div>
        {#if emptyKind === "catalog"}
          <h4>Catalog only addon installed</h4>
          <p>
            {catalogOnlyAddons.join(", ")} is catalog only, so it never returns streams
            in detail. Add a stream addon in Sources to get files or web links.
          </p>
        {:else if emptyKind === "none"}
          <h4>No stream addon enabled</h4>
          <p>
            No enabled addon offers streams for this title. Add a Stremio addon
            in Sources, or use an official handoff below.
          </p>
        {:else}
          <h4>No addon streams for this title</h4>
          <p>
            Enabled addons returned no playable file or web link. The addon has
            no stream for this video or returns torrents which Marquee drops.
            Try another episode or use an official handoff below.
          </p>
        {/if}
        {#if result}
          <p class="stremio-meta num">
            <span class="stremio-video">Video {result.videoId} ({result.stremioType})</span>
          </p>
        {/if}
      </div>
    </div>
  {:else}
    <p class="stremio-meta num">
      {streams.length} {streams.length === 1 ? "result" : "results"} · {playableCount} file {handoffCount} web link
      {#if result}
        <span class="stremio-video">Video {result.videoId} ({result.stremioType})</span>
      {/if}
    </p>
    <ul class="stremio-list">
      {#each streams as item, index (streamKey(item, index))}
        <li class="stremio-row">
          <div class="stremio-main">
            <span class="stremio-quality">{stremioQualityLabel(item)}</span>
            <span class="stremio-addon">{item.addonName}</span>
            {#if item.title}
              <span class="stremio-title">{item.title}</span>
            {/if}
            <span class="stremio-tags">
              <span class="tag kind">{kindLabel(item)}</span>
              {#if stremioHasSubtitles(item)}
                <span class="tag subs">Subtitles ({item.subtitles.length})</span>
              {/if}
              {#if isStremioHandoff(item)}
                <span class="tag handoff">
                  <Icon name="external" size={11} />
                  Web link
                </span>
              {/if}
              {#if item.playable}
                <span class="tag handoff-note">Plays in Marquee</span>
              {:else}
                <span class="tag handoff-note">Opens in browser</span>
              {/if}
            </span>
          </div>
          {#if item.playable}
            <button
              class="button-line stremio-open"
              type="button"
              onclick={() => playStream(item, index)}
              disabled={openingId !== null}
              aria-label={`Play ${stremioQualityLabel(item)} from ${item.addonName} in Marquee`}
              title="Play this addon file in Marquee."
            >
              <Icon name="play" size={14} />
              <span>Play</span>
            </button>
          {:else}
            <button
              class="button-line stremio-open"
              type="button"
              onclick={() => void openStream(item)}
              disabled={openingId !== null}
              aria-label={`Open addon web link ${stremioQualityLabel(item)} from ${item.addonName} in your browser`}
              title="Open the addon web link in your browser. It never plays inside Marquee."
            >
              <Icon name="external" size={14} />
              <span>Open link</span>
            </button>
          {/if}
        </li>
      {/each}
    </ul>
    <p class="stremio-foot">
      Addon files play in Marquee. Web links open in your browser.
    </p>
  {/if}
</div>

<style>
  .stremio-block {
    margin-top: 10px;
  }

  .stremio-note {
    color: var(--muted);
    font-size: 13px;
  }

  .stremio-loading {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 8px;
  }

  .stremio-loading span {
    display: block;
    height: 56px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .stremio-meta {
    color: var(--muted);
    font-size: 12px;
  }

  .stremio-video {
    margin-left: 8px;
    color: var(--muted);
  }

  .stremio-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin: 10px 0 0;
    padding: 0;
    list-style: none;
  }

  .stremio-row {
    display: flex;
    gap: 12px;
    align-items: center;
    justify-content: space-between;
    padding: 10px 12px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .stremio-main {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 8px;
    min-width: 0;
  }

  .stremio-quality {
    color: var(--ink);
    font-size: 14px;
    font-weight: 600;
  }

  .stremio-addon {
    color: var(--muted);
    font-size: 12px;
  }

  .stremio-title {
    flex-basis: 100%;
    overflow: hidden;
    color: var(--ink-2);
    font-size: 13px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .stremio-tags {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
  }

  .tag {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 2px 7px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }

  .tag.kind {
    border-color: rgb(232 196 122 / 0.4);
    color: var(--champagne);
  }

  .tag.subs {
    border-color: var(--line-strong);
    color: var(--ink-2);
  }

  .tag.handoff {
    border-color: var(--line-strong);
    color: var(--ink-2);
  }

  .tag.handoff-note {
    border: 0;
    padding-left: 0;
    color: var(--muted);
    font-weight: 500;
    text-transform: none;
    letter-spacing: 0;
  }

  .stremio-open {
    flex: none;
    min-height: 36px;
  }

  .stremio-open:disabled {
    opacity: 0.5;
    cursor: default;
    transform: none;
  }

  .stremio-foot {
    margin-top: 10px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .stremio-empty {
    display: flex;
    gap: 12px;
    padding: 14px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .empty-icon {
    display: grid;
    flex: none;
    place-items: center;
    width: 36px;
    height: 36px;
    border: 1px solid var(--line-strong);
    border-radius: 50%;
    color: var(--ink-2);
  }

  .stremio-empty h4 {
    font-size: 14px;
    font-weight: 600;
  }

  .stremio-empty p {
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  @media (prefers-reduced-motion: reduce) {
    .stremio-row,
    .stremio-open {
      transition: none;
    }
  }
</style>
