<script lang="ts">
  import { cubicOut } from "svelte/easing";
  import {
    describeApiError,
    extensionList,
    extensionRunPstream,
    extensionVerify,
    isOfflineError,
    setPendingPstreamSelection,
    type ExtensionInfo,
    type ExtensionVerifyResult,
    type ExtensionVerifyRow,
    type PstreamPickerGroup,
    type PstreamPickerStream,
    verifyRowState,
  } from "../api";
  import { watchPath } from "../player/sources";
  import {
    formatContainerLabel,
    formatHintText,
    sourcePlayLabel,
    sourcePlayTitle,
  } from "../player/labels";
  import {
    orderSourceRows,
    pickAutoplayRow,
    qualityRowLabel,
    qualityToken,
    rememberAnimeTitle,
  } from "../player/quality";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import { hasBackend, isTauri } from "../ipc";
  import { browserTabRequestedNotice } from "../open-tab";
  import { openPstreamExternalUrl } from "../pstream";
  import DataNotice from "./DataNotice.svelte";
  import Icon from "./Icon.svelte";

  let {
    titleId,
    tmdbId,
    mediaType,
    season = null,
    episode = null,
    imdbId = null,
    autoplayToken = 0,
    onAutoplaySettled,
  }: {
    titleId: string;
    tmdbId: number | null;
    mediaType: "movie" | "series";
    season?: number | null;
    episode?: number | null;
    imdbId?: string | null;
    /** Increments when an episode row asks this picker to play one exact row. */
    autoplayToken?: number;
    onAutoplaySettled?: (result: { token: number; found: boolean }) => void;
  } = $props();

  type PackFailure = {
    extensionId: string;
    extensionName: string;
    message: string;
  };

  type VerifyPhase = "idle" | "checking" | "done";

  type PackSlot = {
    extension: ExtensionInfo;
    group: PstreamPickerGroup | null;
    failure: PackFailure | null;
    settled: boolean;
    verify: VerifyPhase;
  };

  /**
   * One token's answer. The rows are copied after verification, so an
   * autoplay decision can only ever read the resolve that owns its token.
   */
  type ResolveSnapshot = {
    token: number;
    groups: PstreamPickerGroup[];
    embeds: PlayableEmbed[];
  };

  type PlayableEmbed = {
    url: string;
    embedIndex: number;
    extensionId: string;
    extensionName: string;
    canPlay: boolean;
  };

  type PlayableRow =
    | { kind: "stream"; item: PstreamPickerStream }
    | { kind: "embed"; item: PlayableEmbed };

  let status = $state<"loading" | "ready" | "error">("loading");
  let groups = $state<PstreamPickerGroup[]>([]);
  let extensionMeta = $state<Record<string, ExtensionInfo>>({});
  let packages = $state<string[]>([]);
  let pendingNames = $state<string[]>([]);
  let failures = $state<PackFailure[]>([]);
  let error = $state("");
  let offline = $state(false);
  let openingId = $state<string | null>(null);
  let pendingAutoplay = $state<number | null>(null);
  let lastAutoplayToken = 0;
  let seq = 0;

  const backend = $derived(hasBackend());
  const desktop = $derived(isTauri());
  const visibleStreams = $derived(
    orderSourceRows(
      groups.flatMap((group) =>
        group.streams.filter((item) => item.verifyState !== "dead"),
      ),
      app.defaultQuality,
    ),
  );
  const aliveCount = $derived(
    groups.reduce(
      (total, group) =>
        total + group.streams.filter((item) => item.verifyState === "alive").length,
      0,
    ),
  );
  const unknownCount = $derived(
    groups.reduce(
      (total, group) =>
        total + group.streams.filter((item) => item.verifyState === "unknown").length,
      0,
    ),
  );
  const deadCount = $derived(
    groups.reduce(
      (total, group) =>
        total + group.streams.filter((item) => item.verifyState === "dead").length,
      0,
    ),
  );
  const hasAnyRows = $derived(
    groups.some((group) => group.streams.length > 0 || group.embeds.length > 0),
  );
  const embeds = $derived(embedsFrom(groups));
  const playableEmbeds = $derived(embeds.filter((item) => item.canPlay).length);
  const proxyCount = $derived(visibleStreams.filter((item) => item.needsProxy).length);
  const subtitleCount = $derived(
    visibleStreams.filter((item) => item.hasCaptions).length,
  );
  // VixSrc keeps its own small block above the bulk list for shows and films.
  // Anime titles get AniKoto and HiAnime instead; the Rust resolve answers
  // whether the catalogue kind is anime, so a show never sees an anime pack
  // promoted. The ids stay in the WebView as source identity, never a host.
  const RECOMMENDED_DEFAULT_IDS = ["app.marquee.vixsrc"];
  const RECOMMENDED_ANIME_IDS = [
    "app.marquee.anikoto",
    "app.marquee.hianime",
  ];
  let animeTitle = $state(false);
  // Source identity is the package id Rust ranked. A display name is never
  // used to decide which source a title tries first.
  function matchesExtension(group: PstreamPickerGroup, id: string): boolean {
    return group.extensionId.trim().toLowerCase() === id;
  }
  function recommendedRank(group: PstreamPickerGroup): number {
    const ids = animeTitle ? RECOMMENDED_ANIME_IDS : RECOMMENDED_DEFAULT_IDS;
    const index = ids.findIndex((id) => matchesExtension(group, id));
    return index >= 0 ? index : Number.POSITIVE_INFINITY;
  }
  function isRecommendedExtension(group: PstreamPickerGroup): boolean {
    return Number.isFinite(recommendedRank(group));
  }
  const recommendedGroups = $derived(
    groups
      .filter(
        (group) =>
          isRecommendedExtension(group) && groupStreams(group).length > 0,
      )
      .sort((left, right) => recommendedRank(left) - recommendedRank(right)),
  );
  const bulkGroups = $derived(
    groups.filter((group) => !recommendedGroups.includes(group)),
  );
  function recommendedReason(group: PstreamPickerGroup): string {
    if (matchesExtension(group, "app.marquee.anikoto")) {
      return "Anime episode lists with the entry's own numbering, and the quality the source master exposes.";
    }
    if (matchesExtension(group, "app.marquee.hianime")) {
      return "Anime episode lists with the entry's own numbering, and the quality the Zoko master exposes.";
    }
    return mediaType === "series"
      ? "English subtitles are tried first, and one HLS stream works well for shows."
      : "English subtitles are tried first, and one HLS stream keeps playback simple.";
  }
  // extension_list has no separate provider count field. A pack can state its
  // internal count in its name (the Youplex pack does: "Youplex sources
  // (5 providers)"), so the loading line names the pack and the detail line
  // counts the enabled packages being asked.
  const packageLabel = $derived(joinNames(packages));
  const failureLabel = $derived(joinNames(failures.map((item) => item.extensionName)));
  const firstFailure = $derived(failures[0] ?? null);
  const errorTitle = $derived.by(() => {
    if (offline) return "You are offline";
    if (failures.length === 1) {
      return `${firstFailure?.extensionName ?? "A package"} could not be checked`;
    }
    if (failures.length > 1) return "P-Stream packages could not be checked";
    return "P-Stream sources could not load";
  });
  const errorBody = $derived.by(() => {
    if (offline) {
      return error.length > 0
        ? error
        : "The network is offline, so no package could be asked for this title.";
    }
    if (failures.length > 0) {
      const reason =
        error.length > 0 ? error : (firstFailure?.message ?? "The package did not answer.");
      if (failures.length === 1) {
        return `${reason} A source can be down while the rest of the app works. Try again in a moment.`;
      }
      return `${failureLabel} did not answer. ${reason} A source can be down while the rest of the app works. Try again in a moment.`;
    }
    return error;
  });

  function joinNames(names: string[]): string {
    if (names.length === 0) return "";
    if (names.length === 1) return names[0] ?? "";
    if (names.length === 2) return `${names[0] ?? ""} and ${names[1] ?? ""}`;
    return `${names.slice(0, -1).join(", ")} and ${names[names.length - 1] ?? ""}`;
  }

  /** Newly settled groups fade in. Reduced motion gets no movement at all. */
  function groupIn(_node: HTMLElement) {
    const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    return {
      duration: reduce ? 0 : 150,
      easing: cubicOut,
      css: (value: number) => `opacity: ${value};`,
    };
  }

  /** The headline is a quality only when the pack states one. A server name is never a quality. */
  function rowTitle(item: PstreamPickerStream): string {
    return qualityRowLabel(item);
  }

  /** The pack label stays visible, but never as if it were a quality. */
  function rowLabel(item: PstreamPickerStream): string {
    const name = item.sourceLabel.trim();
    const raw = item.qualityLabel?.trim() ?? "";
    if (!raw) return name;
    const token = qualityToken(raw);
    const rest =
      name && raw.toLowerCase().startsWith(name.toLowerCase())
        ? raw.slice(name.length).replace(/^[\s:·|-]+/, "").trim()
        : raw;
    if (!rest || (token && rest.toLowerCase() === token.label.toLowerCase())) {
      return name;
    }
    return name ? `${name} · ${rest}` : rest;
  }

  function embedsFrom(list: PstreamPickerGroup[]): PlayableEmbed[] {
    return list.flatMap((group) =>
      group.embeds.map((url, embedIndex) => ({
        url,
        embedIndex,
        extensionId: group.extensionId,
        extensionName: group.extensionName,
        canPlay: (() => {
          const resolver = extensionMeta[group.embedResolvers[embedIndex] ?? group.extensionId];
          return resolver?.enabled === true && resolver.embedResolver;
        })(),
      })),
    );
  }

  // The player reads the same catalogue kind when it falls back after a
  // failed source, so the fallback also tries the anime packs first.
  $effect(() => {
    rememberAnimeTitle(titleId, animeTitle);
  });

  // One query per props or autoplay token change. A row Play used to start a
  // second query beside the picker's own query; the two raced and the row
  // could report no source while the picker showed rows. The same promise now
  // fills the picker and answers the autoplay.
  $effect(() => {
    const token = autoplayToken;
    const isAutoplay = token !== lastAutoplayToken;
    if (isAutoplay) {
      lastAutoplayToken = token;
      pendingAutoplay = token;
    } else {
      pendingAutoplay = null;
    }
    const resolve = load(tmdbId, mediaType, season, episode, imdbId);
    if (isAutoplay) void settleAutoplay(token, resolve);
  });

  async function load(
    tmdb: number | null,
    type: "movie" | "series",
    seasonValue: number | null,
    episodeValue: number | null,
    imdb: string | null,
  ): Promise<ResolveSnapshot> {
    const current = ++seq;
    status = "loading";
    error = "";
    offline = false;
    groups = [];
    packages = [];
    pendingNames = [];
    failures = [];
    animeTitle = false;
    const empty = (): ResolveSnapshot => ({ token: current, groups: [], embeds: [] });
    if (!backend || tmdb === null || tmdb <= 0) {
      status = "ready";
      return empty();
    }
    try {
      const installed = await extensionList();
      const pstreamExtensions = installed.filter(
        (entry: ExtensionInfo) =>
          entry.enabled &&
          entry.apiVersion === "1.1" &&
          entry.capabilities.includes("pstream"),
      );
      if (current !== seq) return empty();
      const meta: Record<string, ExtensionInfo> = {};
      for (const entry of installed) meta[entry.id] = entry;
      extensionMeta = meta;
      packages = pstreamExtensions.map((entry) => entry.name);
      pendingNames = [...packages];
      if (pstreamExtensions.length === 0) {
        groups = [];
        status = "ready";
        return empty();
      }
      const slots: PackSlot[] = pstreamExtensions.map((extension) => ({
        extension,
        group: null,
        failure: null,
        settled: false,
        verify: "idle",
      }));
      // Each package settles on its own and fills the shared view as it
      // answers. This promise is the one an autoplay token awaits.
      await Promise.allSettled(
        slots.map((slot) => runPackage(current, slot, tmdb, type, seasonValue, episodeValue, imdb, slots)),
      );
      if (current !== seq) return empty();
      if (slots.every((slot) => slot.group === null) && slots.some((slot) => slot.failure !== null)) {
        error = failures[0]?.message ?? "The package did not answer.";
        status = "error";
        return empty();
      }
      status = "ready";
      await verifySlots(current, slots);
      if (current !== seq) return empty();
      return snapshot(current);
    } catch (caught) {
      if (current !== seq) return empty();
      error = describeApiError(caught);
      offline = isOfflineError(caught);
      status = "error";
      return empty();
    }
  }

  /** Rows appear in the checking state, then one verify call per package. */
  async function verifySlots(current: number, slots: PackSlot[]): Promise<void> {
    const checking = slots.filter((slot) => slot.group && slot.group.streams.length > 0);
    if (checking.length === 0) return;
    for (const slot of checking) slot.verify = "checking";
    for (const group of groups) {
      if (!checking.some((slot) => slot.extension.id === group.extensionId)) continue;
      for (const stream of group.streams) stream.verifyState = "checking";
    }
    groups = [...groups];
    await Promise.all(checking.map((slot) => verifySlot(current, slot)));
  }

  function applyVerification(
    extensionId: string,
    rows: Map<number, ExtensionVerifyRow>,
  ): void {
    // Update the live state group, not the slot's pre-state object. The page
    // renders this array, so the badge and the hidden rows follow it.
    const live = groups.find((group) => group.extensionId === extensionId);
    if (!live) return;
    for (const stream of live.streams) {
      const row = rows.get(stream.streamIndex);
      // No answer means not proven. Such a row stays visible as unknown.
      stream.verifyState = row ? verifyRowState(row) : "unknown";
      stream.decoder = row?.decoder;
      stream.format = row?.format;
    }
  }

  async function verifySlot(current: number, slot: PackSlot): Promise<void> {
    const group = slot.group;
    if (!group) return;
    try {
      const result: ExtensionVerifyResult = await extensionVerify({
        extensionId: group.extensionId,
        tmdbId: tmdbId ?? 0,
        type: mediaType,
        season: mediaType === "series" ? (season ?? 0) : null,
        episode: mediaType === "series" ? (episode ?? 1) : null,
        imdbId,
      });
      if (current !== seq) return;
      applyVerification(
        group.extensionId,
        new Map(result.results.map((row) => [row.index, row])),
      );
    } catch {
      // No answer is not proof of death. Keep the rows as unknown so an
      // unverified source can still be tried instead of being hidden.
      if (current !== seq) return;
      applyVerification(group.extensionId, new Map());
    } finally {
      if (current !== seq) return;
      slot.verify = "done";
      groups = [...groups];
    }
  }

  /** A token's answer copied after verification, immune to later queries. */
  function snapshot(token: number): ResolveSnapshot {
    const copied = groups.map((group) => ({
      ...group,
      streams: group.streams.map((stream) => ({ ...stream })),
      embeds: [...group.embeds],
      embedResolvers: [...group.embedResolvers],
    }));
    return { token, groups: copied, embeds: embedsFrom(copied) };
  }

  async function runPackage(
    current: number,
    slot: PackSlot,
    tmdb: number,
    type: "movie" | "series",
    seasonValue: number | null,
    episodeValue: number | null,
    imdb: string | null,
    slots: PackSlot[],
  ): Promise<void> {
    const extension = slot.extension;
    try {
      const result = await extensionRunPstream(extension.id, {
        tmdbId: tmdb,
        type,
        season: type === "series" ? (seasonValue ?? 0) : null,
        episode: type === "series" ? (episodeValue ?? 1) : null,
        imdbId: imdb,
      });
      if (current !== seq) return;
      if ((result as { anime?: boolean }).anime === true) animeTitle = true;
      const mapped: PstreamPickerStream[] = result.pstreams.map((stream, index) => ({
        url: stream.url,
        kind: stream.kind,
        needsProxy: stream.needsProxy,
        hasCaptions: stream.captions.length > 0,
        captions: stream.captions.map((caption) => ({
          url: caption.url,
          lang: caption.lang,
          label: caption.label,
        })),
        sourceLabel: extension.name,
        qualityLabel: stream.sourceLabel?.trim() || undefined,
        extensionId: extension.id,
        extensionName: extension.name,
        streamIndex: index,
        verifyState: "checking",
      }));
      slot.group = {
        extensionId: extension.id,
        extensionName: extension.name,
        streams: mapped,
        embeds: result.embeds ?? [],
        embedResolvers: result.embedResolvers ?? [],
      };
    } catch (caught) {
      if (current !== seq) return;
      if (isOfflineError(caught)) {
        // Offline is global, not one package's problem. Invalidate the other
        // in-flight package so a late success cannot replace this state.
        error = describeApiError(caught);
        offline = true;
        status = "error";
        seq += 1;
        return;
      }
      // One bad package never blocks the rest. Keep the reason so the group
      // can say which package failed and why.
      slot.failure = {
        extensionId: extension.id,
        extensionName: extension.name,
        message: describeApiError(caught),
      };
    } finally {
      if (current !== seq) return;
      slot.settled = true;
      applySlots(current, slots);
    }
  }

  /**
   * Rebuild the visible groups and failures from the package slots. Rows show
   * as soon as one settled package has a file or a link, while the other slot
   * is still pending. The empty and error states wait until every slot has
   * settled, so a slow package never turns into a false empty answer.
   */
  function applySlots(current: number, slots: PackSlot[]): void {
    if (current !== seq) return;
    const nextGroups: PstreamPickerGroup[] = [];
    const nextFailures: PackFailure[] = [];
    for (const slot of slots) {
      if (slot.group) nextGroups.push(slot.group);
      if (slot.failure) nextFailures.push(slot.failure);
    }
    groups = nextGroups;
    failures = nextFailures;
    // visibleStreams, embeds and the counts are derived from groups, so this
    // assignment rebuilds all of them in the same reactive update.
    pendingNames = slots
      .filter((slot) => !slot.settled)
      .map((slot) => slot.extension.name);
    const pending = slots.some((slot) => !slot.settled);
    const hasRows = nextGroups.some(
      (group) => group.streams.length > 0 || group.embeds.length > 0,
    );
    if (pending && !hasRows) return;
    status = "ready";
  }

  function retry(): void {
    void load(tmdbId, mediaType, season, episode, imdbId);
  }

  /**
   * Recommended groups first, then the rest in their existing order. The
   * snapshot is used so an autoplay decision reads the group order that
   * belongs to its own token.
   */
  function autoplayGroups(list: PstreamPickerGroup[]): PstreamPickerGroup[] {
    const recommended = list
      .filter(
        (group) =>
          Number.isFinite(recommendedRank(group)) &&
          group.streams.length > 0,
      )
      .sort((left, right) => recommendedRank(left) - recommendedRank(right));
    const rest = list.filter((group) => !recommended.includes(group));
    return [...recommended, ...rest];
  }

  function firstPlayableRow(resolved: ResolveSnapshot): PlayableRow | null {
    const streams = autoplayGroups(resolved.groups).flatMap((group) =>
      group.streams.filter((item) => item.verifyState !== "dead"),
    );
    // Package rank wins over row state: for anime, one alive row from AniFlow
    // must not jump ahead of AniKoto or HiAnime. The picker mirrors Rust's
    // autoplay_pick, so the first attempted package is the recommended one.
    const streamsWithPackage = streams.map((item) => ({
      ...item,
      extensionId: item.extensionId,
    }));
    const picked = pickAutoplayRow(
      streamsWithPackage,
      animeTitle,
      app.defaultQuality,
    );
    if (picked) return { kind: "stream", item: picked };
    const embed = resolved.embeds.find((item) => item.canPlay);
    return embed ? { kind: "embed", item: embed } : null;
  }

  /**
   * Wait for this token's own query before deciding. The row Play and the
   * picker read the same promise, so a visible row can always be played.
   */
  async function settleAutoplay(
    token: number,
    resolve: Promise<ResolveSnapshot>,
  ): Promise<void> {
    const resolved = await resolve;
    if (pendingAutoplay !== token) return;
    pendingAutoplay = null;
    const row = firstPlayableRow(resolved);
    if (row) {
      if (row.kind === "stream") playStream(row.item);
      else playEmbed(row.item);
    }
    onAutoplaySettled?.({ token, found: row !== null });
  }

  function streamKey(item: PstreamPickerStream): string {
    return `${item.extensionId}:${item.streamIndex}:${item.kind}`;
  }

  function groupStreams(group: PstreamPickerGroup): PstreamPickerStream[] {
    return orderSourceRows(
      group.streams.filter((item) => item.verifyState !== "dead"),
      app.defaultQuality,
    );
  }

  function groupDead(group: PstreamPickerGroup): number {
    return group.streams.length - groupStreams(group).length;
  }

  function groupSettled(group: PstreamPickerGroup): boolean {
    return group.streams.every(
      (item) =>
        item.verifyState === "alive" ||
        item.verifyState === "unknown" ||
        item.verifyState === "dead",
    );
  }

  function groupEmbeds(group: PstreamPickerGroup): PlayableEmbed[] {
    return embeds.filter((item) => item.extensionId === group.extensionId);
  }

  /**
   * A click is a manual choice. It wins over an autoplay decision still waiting
   * on its query, and the caller that asked for autoplay hears back once.
   */
  function cancelPendingAutoplay(): void {
    if (pendingAutoplay === null) return;
    const token = pendingAutoplay;
    pendingAutoplay = null;
    onAutoplaySettled?.({ token, found: true });
  }

  function playStream(item: PstreamPickerStream): void {
    if (!tmdbId) return;
    cancelPendingAutoplay();
    setPendingPstreamSelection({
      extensionId: item.extensionId,
      tmdbId,
      type: mediaType,
      season: mediaType === "series" ? (season ?? 0) : null,
      episode: mediaType === "series" ? (episode ?? 1) : null,
      streamIndex: item.streamIndex,
      embedIndex: null,
      titleId,
    });
    router.navigate(watchPath(titleId));
  }

  /**
   * A source that only finds an embed link plays it in Marquee when the
   * package also defines `pstream.embed`. The page sends the index of the link;
   * Rust reloads the resolve result and reads the URL itself.
   */
  function playEmbed(item: {
    extensionId: string;
    embedIndex: number;
    canPlay: boolean;
  }): void {
    if (!tmdbId || !item.canPlay) return;
    cancelPendingAutoplay();
    setPendingPstreamSelection({
      extensionId: item.extensionId,
      tmdbId,
      type: mediaType,
      season: mediaType === "series" ? (season ?? 0) : null,
      episode: mediaType === "series" ? (episode ?? 1) : null,
      streamIndex: 0,
      embedIndex: item.embedIndex,
      titleId,
    });
    router.navigate(watchPath(titleId));
  }

  async function openEmbed(embed: PlayableEmbed): Promise<void> {
    if (!tmdbId || tmdbId <= 0) return;
    openingId = `${embed.extensionId}:${embed.embedIndex}`;
    try {
      const opened = await openPstreamExternalUrl({
        extensionId: embed.extensionId,
        embedIndex: embed.embedIndex,
        tmdbId,
        type: mediaType,
        season,
        episode,
        imdbId,
        externalUrl: embed.url,
      });
      app.showNotice({
        tone: "info",
        title: "Source link requested",
        ...browserTabRequestedNotice(opened.displayHost, opened.url),
      });
    } catch (caught) {
      app.showNotice({
        tone: "warning",
        title: "The source link could not open",
        body: describeApiError(caught),
      });
    } finally {
      openingId = null;
    }
  }
</script>

{#snippet streamRow(item: PstreamPickerStream)}
  <li class="pstream-row">
    <div class="pstream-main">
      <span class="pstream-quality">{rowTitle(item)}</span>
      <span class="pstream-addon">{rowLabel(item)}</span>
      <span class="pstream-tags">
        <span class="tag kind">{formatContainerLabel(item.format, item.kind)}</span>
        {#if item.needsProxy || item.decoder === "native"}
          <span class="tag proxy">Via proxy</span>
        {:else}
          <span class="tag direct">Direct</span>
        {/if}
        {#if item.hasCaptions}
          <span class="tag subs">Subtitles (<span class="num">{item.captions.length}</span>)</span>
        {/if}
        {#if item.verifyState === "checking"}
          <span class="tag checking" role="status">Checking</span>
        {:else if item.verifyState === "unknown"}
          <span class="tag may-work">May work</span>
        {/if}
        {#if item.verifyState !== "checking"}
          <span class="tag handoff-note" title={sourcePlayTitle(item)}>{sourcePlayLabel(item)}</span>
        {/if}
      </span>
      {#if item.verifyState === "unknown"}
        <span class="pstream-unverified">Not prechecked. It may still play; the player falls back after 30 seconds if it does not.</span>
      {/if}
      {#if formatHintText(item.format)}
        <span class="pstream-unverified">
          {formatHintText(item.format)}{#if item.decoder === "native"} · Opens in the native player{/if}
        </span>
      {/if}
    </div>
    <button
      class="button-line pstream-open"
      type="button"
      onclick={() => playStream(item)}
      disabled={openingId !== null || item.verifyState === "checking"}
      aria-label={`Play ${rowTitle(item)} from ${item.sourceLabel} in Marquee`}
      title={item.verifyState === "checking"
        ? "This source is being checked. It plays once the check answers."
        : item.verifyState === "unknown"
          ? "Not prechecked. Play it anyway. If it fails, the player falls back after 30 seconds."
          : "Play this P-Stream file in Marquee. Proxy streams never expose headers to the page."}
    >
      <Icon name="play" size={14} />
      <span>Play</span>
    </button>
  </li>
{/snippet}

{#snippet embedRow(embed: PlayableEmbed)}
  <li class="pstream-row">
    <div class="pstream-main">
      <span class="pstream-quality">Source link</span>
      <span class="pstream-addon">{embed.extensionName}</span>
      <span class="pstream-tags">
        <span class="tag handoff"><Icon name="external" size={11} /> Web link</span>
        {#if embed.canPlay}
          <span class="tag handoff-note">Plays in Marquee</span>
        {:else if backend}
          <span class="tag handoff-note">Opens in browser</span>
        {:else}
          <span class="tag handoff-note">Handoff unavailable</span>
        {/if}
      </span>
    </div>
    <div class="pstream-actions">
      {#if embed.canPlay}
        <button
          class="button-line pstream-open"
          type="button"
          onclick={() => playEmbed(embed)}
          disabled={openingId !== null}
          aria-label={`Play the source link from ${embed.extensionName} in Marquee`}
          title="Resolve this source link and play it in Marquee. The page sends the index, never the URL."
        >
          <Icon name="play" size={14} />
          <span>Play</span>
        </button>
      {/if}
      <button
        class="button-line pstream-open"
        type="button"
        onclick={() => void openEmbed(embed)}
        disabled={openingId !== null || !backend}
        aria-label={`Open source link from ${embed.extensionName} in your browser`}
        title={!backend
          ? "Opening a source link needs the desktop app or the self-hosted server."
          : "Open the source link in your browser. It never plays inside Marquee."}
      >
        <Icon name="external" size={14} />
        <span>Open link</span>
      </button>
    </div>
  </li>
{/snippet}

<div class="pstream-block">
  {#if !backend}
    <p class="pstream-note">P-Stream and Aether run in the desktop app. This preview keeps a desktop only note.</p>
  {:else if status === "error"}
    <DataNotice
      title={errorTitle}
      body={errorBody}
      tone={offline ? "warning" : "error"}
      actionLabel="Try again"
      onAction={retry}
    />
  {:else if tmdbId === null || tmdbId <= 0}
    <div class="pstream-empty">
      <span class="empty-icon" aria-hidden="true"><Icon name="info" size={18} /></span>
      <div>
        <h4>No TMDB id for this title</h4>
        <p>P-Stream packages search by TMDB id. This title has none yet, so no package can be queried.</p>
      </div>
    </div>
  {:else}
    {#if status === "loading" || pendingNames.length > 0}
      <div class="pstream-state" role="status">
        <span class="pstream-spinner" aria-hidden="true"></span>
        <div class="pstream-state-copy">
          <p class="pstream-state-title">
            {#if packages.length > 0}
              Checking {packageLabel}
            {:else}
              Checking P-Stream and Aether sources
            {/if}
          </p>
          <p class="pstream-state-detail">
            {#if packages.length > 0}
              {packages.length} enabled {packages.length === 1 ? "package" : "packages"}. Each searches its own providers, so this can take a few seconds.
            {:else}
              Reading the enabled packages.
            {/if}
          </p>
          {#if pendingNames.length > 0}
            <p class="pstream-state-pending">Still asking: {joinNames(pendingNames)}.</p>
          {/if}
        </div>
      </div>
    {/if}
    {#if status === "ready" && !hasAnyRows}
    <div class="pstream-empty">
      <span class="empty-icon" aria-hidden="true"><Icon name={packages.length === 0 ? "info" : "search"} size={18} /></span>
      <div>
        {#if packages.length === 0}
          <h4>No P-Stream package enabled</h4>
          <p>Enable a P-Stream or Aether package in Sources to check this title. Disabled packages are never queried.</p>
        {:else}
          <h4>No sources found this title</h4>
          <p>{packages.length} enabled {packages.length === 1 ? "package checked its" : "packages checked their"} providers and found no playable file or source link for this title. A source can miss a new, regional or niche release. Try another episode, or use an official handoff below.</p>
          {#if failures.length > 0}
            <p class="pstream-empty-warn">{failureLabel} did not answer: {firstFailure?.message ?? "The package did not answer."}</p>
          {/if}
        {/if}
      </div>
    </div>
    {:else if status === "ready" && hasAnyRows}
    <p class="pstream-meta">
      <strong class="pstream-total num">{aliveCount + unknownCount}</strong>
      {aliveCount + unknownCount === 1 ? "stream" : "streams"} · <span class="num">{proxyCount}</span> via proxy · <span class="num">{subtitleCount}</span> with subtitles · <span class="num">{embeds.length}</span> source {embeds.length === 1 ? "link" : "links"} · <span class="num">{aliveCount}</span> verified · <span class="num">{unknownCount}</span> may work{#if deadCount > 0} · <span class="num">{deadCount}</span> unavailable{/if}
    </p>
    {#each failures as failure (failure.extensionId)}
      <p class="pstream-warning" role="status">
        <span class="warning-icon" aria-hidden="true"><Icon name="alert" size={14} /></span>
        <span><b>{failure.extensionName}</b> did not answer. {failure.message} Results below come from the packages that did.</span>
      </p>
    {/each}
    {#if embeds.length > 0}
      <p class="pstream-sub">
        {#if playableEmbeds > 0}
          <span class="num">{playableEmbeds}</span> of <span class="num">{embeds.length}</span> source {embeds.length === 1 ? "link plays" : "links play"} in Marquee. The rest open in your browser.
        {:else}
          Source links open in your browser. These packages find a link but do not define <code>pstream.embed</code>, so Marquee cannot turn one into a file.
        {/if}
      </p>
    {/if}
    {#if mediaType === "series" && season !== null && episode !== null}
      <p class="pstream-sub num">Sources for S{season} E{episode}</p>
    {/if}
    {#each recommendedGroups as recommendedGroup (recommendedGroup.extensionId)}
      <section
        class="pstream-recommend"
        aria-label={`Recommended: ${recommendedGroup.extensionName}`}
      >
        <div class="pstream-recommend-head">
          <span class="tag recommend">Recommended</span>
          <h4>{recommendedGroup.extensionName}</h4>
        </div>
        <p class="pstream-recommend-copy">{recommendedReason(recommendedGroup)}</p>
        <ul class="pstream-list">
          {#each groupStreams(recommendedGroup) as item (streamKey(item))}
            {@render streamRow(item)}
          {/each}
        </ul>
        {#if groupEmbeds(recommendedGroup).length > 0}
          <ul class="pstream-list">
            {#each groupEmbeds(recommendedGroup) as embed (embed.extensionId + embed.url)}
              {@render embedRow(embed)}
            {/each}
          </ul>
        {/if}
        {#if groupDead(recommendedGroup) > 0}
          <p class="pstream-unavailable" role="status"><span class="num">{groupDead(recommendedGroup)}</span> sources unavailable right now</p>
        {/if}
      </section>
    {/each}
    {#each bulkGroups as group (group.extensionId)}
      <div class="pstream-group" in:groupIn>
        {#if groupStreams(group).length > 0}
          <ul class="pstream-list">
            {#each groupStreams(group) as item (streamKey(item))}
              {@render streamRow(item)}
            {/each}
          </ul>
        {:else if group.streams.length > 0 && groupSettled(group)}
          <div class="pstream-empty">
            <span class="empty-icon" aria-hidden="true"><Icon name="alert" size={18} /></span>
            <div>
              <h4>{group.extensionName} sources unavailable</h4>
              <p>Every file this package found for this title failed its check. No source was served. Try another episode, or use an official handoff below.</p>
            </div>
          </div>
        {/if}
        {#if groupEmbeds(group).length > 0}
          <ul class="pstream-list">
            {#each groupEmbeds(group) as embed (embed.extensionId + embed.url)}
              {@render embedRow(embed)}
            {/each}
          </ul>
        {/if}
        {#if groupDead(group) > 0}
          <p class="pstream-unavailable" role="status"><span class="num">{groupDead(group)}</span> sources unavailable right now</p>
        {/if}
      </div>
    {/each}
      <p class="pstream-foot">
        {desktop
          ? "Proxy streams load through the local proxy. The page never sends custom headers."
          : "Proxy streams load through the server's authenticated stream route. The page never sends custom headers."}
      </p>
    {/if}
  {/if}
</div>

<style>
  .pstream-block {
    margin-top: 10px;
  }

  .pstream-note {
    color: var(--muted);
    font-size: 13px;
  }

  .pstream-state {
    display: flex;
    gap: 12px;
    align-items: flex-start;
    padding: 14px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .pstream-spinner {
    flex: none;
    width: 16px;
    height: 16px;
    margin-top: 2px;
    border: 2px solid var(--line-strong);
    border-top-color: var(--ember);
    border-radius: 50%;
    animation: pstream-spin 900ms linear infinite;
  }

  .pstream-state-copy {
    min-width: 0;
  }

  .pstream-state-title {
    color: var(--ink);
    font-size: 14px;
    font-weight: 600;
  }

  .pstream-state-detail {
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .pstream-state-pending {
    margin-top: 6px;
    color: var(--ink-2);
    font-size: 12px;
    line-height: 1.5;
  }

  .pstream-meta {
    color: var(--muted);
    font-size: 12px;
  }

  .pstream-total {
    color: var(--ink);
    font-size: 14px;
    font-weight: 600;
  }

  .pstream-warning {
    display: flex;
    gap: 8px;
    align-items: flex-start;
    margin-top: 10px;
    padding: 9px 11px;
    border: 1px solid var(--line);
    border-left: 2px solid var(--champagne);
    border-radius: 10px;
    background: var(--panel);
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .pstream-warning b {
    color: var(--ink-2);
    font-weight: 600;
  }

  .warning-icon {
    display: grid;
    flex: none;
    place-items: center;
    margin-top: 1px;
    color: var(--champagne);
  }

  .pstream-sub {
    margin-top: 10px;
    color: var(--muted);
    font-size: 12px;
  }

  .pstream-recommend {
    margin-top: 12px;
    padding: 12px 14px;
    border: 1px solid rgb(232 196 122 / 0.42);
    border-radius: 14px;
    background:
      radial-gradient(80% 120% at 8% 0%, rgb(245 165 36 / 0.08), transparent 60%),
      var(--panel);
  }

  .pstream-recommend-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 8px;
  }

  .pstream-recommend-head h4 {
    color: var(--ink);
    font-size: 15px;
    font-weight: 600;
  }

  .pstream-recommend-copy {
    margin-top: 4px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .pstream-recommend .pstream-list {
    margin-top: 8px;
  }

  .pstream-recommend .pstream-row {
    border-color: rgb(232 196 122 / 0.24);
    background: rgb(12 9 6 / 0.18);
  }

  .pstream-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin: 10px 0 0;
    padding: 0;
    list-style: none;
  }

  .pstream-row {
    display: flex;
    gap: 12px;
    align-items: center;
    justify-content: space-between;
    padding: 10px 12px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .pstream-main {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 8px;
    min-width: 0;
  }

  .pstream-quality {
    color: var(--ink);
    font-size: 14px;
    font-weight: 600;
  }

  .pstream-addon {
    color: var(--muted);
    font-size: 12px;
  }

  .pstream-tags {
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

  .tag.proxy {
    border-color: rgb(232 196 122 / 0.4);
    color: var(--champagne);
  }

  .tag.direct,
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

  .tag.checking {
    border-color: var(--line-strong);
    color: var(--muted);
    animation: checking-pulse 1400ms ease-in-out infinite;
  }

  .tag.may-work {
    border-color: var(--line-strong);
    color: var(--muted);
    font-weight: 600;
    text-transform: none;
    letter-spacing: 0;
  }

  .tag.recommend {
    border-color: rgb(232 196 122 / 0.42);
    color: var(--champagne);
  }

  .pstream-unverified {
    flex-basis: 100%;
    color: var(--muted);
    font-size: 11px;
    line-height: 1.5;
  }

  .pstream-group + .pstream-group {
    margin-top: 14px;
  }

  .pstream-unavailable {
    margin-top: 8px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .pstream-open {
    flex: none;
    min-height: 36px;
  }

  .pstream-actions {
    display: flex;
    flex: none;
    gap: 8px;
    align-items: center;
  }

  .pstream-open:disabled {
    opacity: 0.5;
    cursor: default;
    transform: none;
  }

  .pstream-foot {
    margin-top: 10px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .pstream-empty {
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

  .pstream-empty h4 {
    font-size: 14px;
    font-weight: 600;
  }

  .pstream-empty p {
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .pstream-empty .pstream-empty-warn {
    margin-top: 6px;
    color: var(--champagne);
    font-size: 12px;
  }

  @keyframes pstream-spin {
    to {
      transform: rotate(360deg);
    }
  }

  @keyframes checking-pulse {
    0%,
    100% {
      opacity: 0.55;
      transform: translateY(0);
    }
    50% {
      opacity: 1;
      transform: translateY(-1px);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .pstream-spinner {
      animation: none;
      border-top-color: var(--muted);
    }

    .tag.checking {
      animation: none;
      opacity: 1;
    }

    .pstream-row,
    .pstream-open {
      transition: none;
    }
  }
</style>
