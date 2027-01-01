<script lang="ts">
  import {
    continueList,
    describeApiError,
    extensionList,
    playerSourceOpen,
    seasonDetail,
    stremioAddonList,
    type ApiEpisode,
    type CatalogueDetail,
    type ExtensionInfo,
    type StremioAddonInfo,
  } from "../api";
  import { hasBackend } from "../ipc";
  import { backdropUrl, detailPosterUrl, posterUrl, thumbUrl } from "../data/tmdb";
  import RatingBadge from "./RatingBadge.svelte";
  import {
    formatCount,
    formatEpisodeCode,
    formatRemaining,
    formatRuntime,
    formatYearRange,
    kindLabel,
    positionPercent,
    pluralize,
  } from "../format";
  import {
    firstActionableTile,
    groupWatchOffers,
    providerDisplayName,
    resolveProviderTarget,
    watchTileLabel,
    type WatchTile,
  } from "../offers";
  import { isCataloguePlayableTitle, watchPath } from "../player/sources";
  import {
    playResumeSource,
    resolveResumeSources,
  } from "../player/resume-sources";
  import {
    recallDetailSelection,
    recallResumeSource,
    rememberDetailSelection,
    rememberResumeSource,
  } from "../player/selection-memory";
  import { browserTabRequestedNotice } from "../open-tab";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import { openOfferTarget } from "../state/offer-actions";
  import type { Episode } from "../types";
  import Artwork from "./Artwork.svelte";
  import AttributionFooter from "./AttributionFooter.svelte";
  import DataNotice from "./DataNotice.svelte";
  import Icon from "./Icon.svelte";
  import ProviderMark from "./ProviderMark.svelte";
  import PstreamStreams from "./PstreamStreams.svelte";
  import { rememberPstreamPlaybackContext } from "./Player.svelte";
  import StremioStreams from "./StremioStreams.svelte";

  let {
    detail,
    focusWatch = false,
  }: {
    detail: CatalogueDetail;
    focusWatch?: boolean;
  } = $props();

  const isSeries = $derived(
    detail.kind !== "film" &&
      (detail.seasonCount !== undefined || detail.seasons.length > 0),
  );
  const seasonNumbers = $derived.by(() => {
    const numbered = detail.seasons
      .filter((season) => season.seasonNumber > 0)
      .map((season) => season.seasonNumber);
    if (numbered.length > 0) return numbered;
    const count = detail.seasonCount ?? 1;
    return Array.from({ length: count }, (_, index) => index + 1);
  });
  const seasonCount = $derived(seasonNumbers.length);
  let selectedSeason = $state(0);

  // An episode row's Play asks for one exact season and number. It wins over
  // the season chip until the chip changes, so the picker queries what plays.
  let requestedEpisode = $state<{ season: number; number: number } | null>(null);
  let autoplayToken = $state(0);
  let autoplayRow = $state<string | null>(null);
  let autoplayEmpty = $state<string | null>(null);
  let resumeStatus = $state<"idle" | "resolving">("idle");
  let resumeNote = $state("");
  let focusWatchScrolled = false;

  let episodes = $state<Episode[]>([]);
  let episodeStatus = $state<"idle" | "loading" | "ready" | "error">("idle");
  let episodeError = $state("");
  let loadedSeason = $state<number | null>(null);
  let failedSeason = $state<number | null>(null);
  let episodeSeq = 0;

  // The player route unmounts this page. Restore the season and episode the
  // user left from, so Back from the player lands on the same rows and the
  // same source query. A first visit still opens the next up season.
  let selectionRestoredFor: string | null = null;
  $effect(() => {
    if (selectionRestoredFor === detail.id) return;
    selectionRestoredFor = detail.id;
    const remembered = recallDetailSelection(detail.id);
    if (remembered) {
      selectedSeason = remembered.season;
      requestedEpisode =
        remembered.episode !== null
          ? { season: remembered.season, number: remembered.episode }
          : null;
      return;
    }
    selectedSeason =
      detail.nextUp?.season ??
      seasonNumbers[seasonNumbers.length - 1] ??
      1;
  });

  $effect(() => {
    if (!isSeries) return;
    const season = selectedSeason;
    if (season <= 0) return;
    if (loadedSeason === season || episodeStatus === "loading") return;
    if (failedSeason === season) return;
    void loadSeason(season);
  });

  $effect(() => {
    // One scroll per visit. A later season load must not yank the page again.
    if (!focusWatch || focusWatchScrolled) return;
    focusWatchScrolled = true;
    const target = focusWatchSection();
    const frame = requestAnimationFrame(() => scrollToSection(target));
    return () => cancelAnimationFrame(frame);
  });

  const episodesForSeason = $derived(
    episodes.filter((episode) => episode.season === selectedSeason),
  );
  const totalEpisodes = $derived.by(() => {
    if (detail.episodeCount !== undefined) return detail.episodeCount;
    const counted = detail.seasons.reduce(
      (total, season) => total + season.episodeCount,
      0,
    );
    return counted > 0 ? counted : episodes.length;
  });
  const watchedCount = $derived(app.watchedCount(detail.id));
  const watchedPercent = $derived(
    positionPercent(watchedCount, totalEpisodes),
  );
  const nextEpisode = $derived.by(() => {
    if (!isSeries) return undefined;
    if (detail.nextUp && detail.nextUp.season === selectedSeason) {
      const highlighted = episodesForSeason.find(
        (episode) => episode.number === detail.nextUp?.episode,
      );
      if (highlighted) return highlighted;
    }
    return episodesForSeason.find(
      (episode) =>
        !app.isEpisodeWatched(detail.id, episode.season, episode.number),
    );
  });
  const seasonWatched = $derived(
    app.markedSeasonWatched(detail.id, selectedSeason, episodesForSeason),
  );
  const filmProgress = $derived.by(() => {
    if (isSeries) return undefined;
    const local = app.getProgress(detail.id);
    if (local) return local;
    const summary = detail.progress ?? detail.library?.progress;
    if (summary && summary.durationSec > 0) {
      return {
        positionMin: Math.round(summary.positionSec / 60),
        totalMin: Math.round(summary.durationSec / 60),
      };
    }
    return undefined;
  });
  const inList = $derived(app.isInMyList(detail.id));
  const playable = $derived(isCataloguePlayableTitle(detail.id));
  // Watch history means a saved position or a watched episode. A fresh show
  // has a next up row but no history, so it keeps the where to watch jump.
  const hasHistory = $derived.by(() => {
    if (isSeries) {
      const summary = detail.progress ?? detail.library?.progress;
      return (
        watchedCount > 0 ||
        Boolean(summary && (summary.positionSec > 0 || summary.percent > 0))
      );
    }
    return Boolean(filmProgress);
  });

  const watchGroups = $derived(
    playable ? [] : groupWatchOffers(detail, app.region),
  );
  const serverTiles = $derived(
    watchGroups
      .flatMap((group) => group.tiles)
      .filter((tile) => tile.provider.local),
  );
  const officialGroups = $derived(
    watchGroups
      .map((group) => ({
        ...group,
        tiles: group.tiles.filter((tile) => !tile.provider.local),
      }))
      .filter((group) => group.tiles.length > 0),
  );
  const backend = $derived(hasBackend());
  let enabledPstream = $state(0);
  let enabledStremio = $state(0);

  // The row Play is only honest when a package can actually be queried. With
  // no backend there are no source packages, so the button explains that.
  $effect(() => {
    if (!backend) return;
    let active = true;
    void Promise.all([extensionList(), stremioAddonList()])
      .then(([extensions, addons]: [ExtensionInfo[], StremioAddonInfo[]]) => {
        if (!active) return;
        enabledPstream = extensions.filter(
          (entry) =>
            entry.enabled &&
            entry.apiVersion === "1.1" &&
            entry.capabilities.includes("pstream"),
        ).length;
        enabledStremio = addons.filter((entry) => entry.enabled).length;
      })
      .catch(() => {
        if (!active) return;
        enabledPstream = 0;
        enabledStremio = 0;
      });
    return () => {
      active = false;
    };
  });

  const stremioSeason = $derived.by(() => {
    if (!isSeries) return null;
    if (requestedEpisode) return requestedEpisode.season;
    if (selectedSeason > 0) return selectedSeason;
    return detail.nextUp?.season ?? 1;
  });
  const stremioEpisode = $derived.by(() => {
    if (!isSeries) return null;
    if (requestedEpisode && requestedEpisode.season === stremioSeason) {
      return requestedEpisode.number;
    }
    if (nextEpisode && nextEpisode.season === stremioSeason) return nextEpisode.number;
    if (detail.nextUp && detail.nextUp.season === stremioSeason) return detail.nextUp.episode;
    return 1;
  });
  const pstreamTmdbId = $derived.by(() => {
    const found = detail.externalIds.find((entry) => entry.source === "tmdb");
    if (!found) return null;
    const parsed = Number.parseInt(found.id, 10);
    if (!Number.isFinite(parsed) || parsed <= 0) return null;
    return parsed;
  });
  const pstreamType = $derived.by((): "movie" | "series" => {
    return detail.kind === "film" ? "movie" : "series";
  });
  const pstreamImdbId = $derived.by(() => {
    const found = detail.externalIds.find((entry) => entry.source === "imdb");
    if (!found || found.id.trim().length === 0) return null;
    return found.id.trim();
  });
  const canQuerySources = $derived(
    backend && pstreamTmdbId !== null && enabledPstream + enabledStremio > 0,
  );
  const sourceDisabledReason = $derived.by(() => {
    if (!backend) return "Sources run in the desktop app.";
    if (pstreamTmdbId === null) return "This title has no TMDB id.";
    if (enabledPstream + enabledStremio === 0) return "No source package is enabled.";
    return "";
  });
  // The player loads the same package rows when it opens a P-Stream source.
  // Give it the exact ids the picker queries with, including the IMDb id.
  $effect(() => {
    rememberPstreamPlaybackContext({
      titleId: detail.id,
      tmdbId: pstreamTmdbId,
      type: pstreamType,
      season: pstreamType === "series" ? (stremioSeason ?? 0) : null,
      episode: pstreamType === "series" ? (stremioEpisode ?? 1) : null,
      imdbId: pstreamImdbId,
    });
  });
  const primaryTile = $derived(
    firstActionableTile(watchGroups, app.subscribed),
  );
  const bestTileId = $derived(primaryTile?.id);
  const primaryTarget = $derived.by(() => {
    if (!primaryTile) return null;
    return resolveProviderTarget(
      primaryTile.provider.id,
      detail,
      app.region,
      primaryTile.offer?.deepLink,
    );
  });
  const remainingLabel = $derived.by(() => {
    if (isSeries) {
      const summary = detail.progress ?? detail.library?.progress;
      if (
        summary &&
        summary.positionSec > 0 &&
        summary.durationSec > summary.positionSec
      ) {
        return formatRemaining(
          Math.round((summary.durationSec - summary.positionSec) / 60),
        );
      }
      return undefined;
    }
    if (filmProgress) {
      const left = filmProgress.totalMin - filmProgress.positionMin;
      return left > 0 ? formatRemaining(left) : undefined;
    }
    return undefined;
  });
  const primaryLabel = $derived.by(() => {
    if (hasHistory) {
      return remainingLabel ? `Resume · ${remainingLabel}` : "Resume";
    }
    if (!primaryTarget) return "Where to watch";
    if (remainingLabel) {
      return primaryTarget.providerNamed
        ? `Continue on ${providerDisplayName(primaryTarget.provider)} · ${remainingLabel}`
        : `Where to watch · ${remainingLabel}`;
    }
    return primaryTarget.label;
  });
  const primaryAria = $derived(
    hasHistory
      ? `Resume ${detail.title} from your progress`
      : primaryTarget
        ? `${detail.title}: ${primaryLabel}. Opens in your browser.`
        : `Where to watch ${detail.title}`,
  );

  const moreTitles = $derived(detail.recommendations);
  const creators = $derived(
    detail.creators.length > 0
      ? detail.creators
      : detail.credits
          .filter((credit) => {
            const role = credit.role.toLowerCase();
            return role.includes("creator") || role.includes("director");
          })
          .map((credit) => credit.name),
  );
  const cast = $derived(
    detail.cast.length > 0
      ? detail.cast
      : detail.credits
          .filter((credit) => credit.role === "Actor")
          .map((credit) => credit.name),
  );
  const externalLabel = $derived(
    detail.externalIds
      .filter((external) => external.primary || external.source === "imdb")
      .map((external) => {
        const source =
          external.source === "internetarchive"
            ? "Internet Archive"
            : external.source.toUpperCase();
        return `${source} ${external.id}`;
      })
      .join(" · "),
  );
  const trailer = $derived(
    detail.videos.find(
      (video) =>
        video.site === "YouTube" &&
        video.official &&
        (video.type === "Trailer" || video.type === "Teaser"),
    ) ?? detail.videos.find((video) => video.site === "YouTube"),
  );

  async function loadSeason(season: number): Promise<void> {
    const current = ++episodeSeq;
    episodeStatus = "loading";
    episodeError = "";
    episodes = [];
    try {
      const payload = await seasonDetail({
        titleId: detail.id,
        season,
      });
      if (current !== episodeSeq) return;
      const mapped: Episode[] = payload.episodes.map((episode: ApiEpisode) => ({
        id: episode.id,
        titleId: episode.titleId,
        season: episode.season,
        number: episode.number,
        title: episode.name,
        airDate: episode.airDate ?? undefined,
        runtimeMin: episode.runtimeMin ?? undefined,
        stillPath: episode.stillPath ?? undefined,
        watched: episode.watched,
      }));
      episodes = mapped;
      loadedSeason = season;
      failedSeason = null;
      episodeStatus = "ready";
      app.syncEpisodeWatchState(detail.id, season, mapped);
    } catch (error) {
      if (current !== episodeSeq) return;
      episodeError = describeApiError(error);
      failedSeason = season;
      episodeStatus = "error";
    }
  }

  function retrySeason(): void {
    failedSeason = null;
    void loadSeason(selectedSeason);
  }

  function episodeKey(season: number, number: number): string {
    return `${season}:${number}`;
  }

  function selectSeason(season: number): void {
    // A stale requested episode must never survive a season chip change.
    requestedEpisode = null;
    autoplayEmpty = null;
    selectedSeason = season;
    rememberDetailSelection(detail.id, { season, episode: null });
  }

  /**
   * A row click picks the season and episode for the source picker below
   * without starting playback. The Play button keeps its own direct path.
   */
  function selectEpisode(episode: Episode): void {
    if (selectedSeason !== episode.season) selectedSeason = episode.season;
    requestedEpisode = { season: episode.season, number: episode.number };
    autoplayEmpty = null;
    rememberDetailSelection(detail.id, {
      season: episode.season,
      episode: episode.number,
    });
  }

  function playEpisode(episode: Episode): void {
    if (!canQuerySources) return;
    selectEpisode(episode);
    const key = episodeKey(episode.season, episode.number);
    autoplayRow = key;
    autoplayEmpty = null;
    autoplayToken += 1;
  }

  function handleAutoplaySettled(result: { token: number; found: boolean }): void {
    if (result.token !== autoplayToken) return;
    if (!result.found && autoplayRow !== null) {
      autoplayEmpty = autoplayRow;
    }
    autoplayRow = null;
  }

  function scrollToSection(id: string): void {
    const target = document.getElementById(id);
    if (!target) return;
    const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    target.scrollIntoView({
      behavior: reduce ? "auto" : "smooth",
      block: "start",
    });
  }

  function focusWatchSection(): "your-progress" | "where-to-watch" {
    return hasHistory ? "your-progress" : "where-to-watch";
  }

  function activatePrimary(): void {
    if (hasHistory) {
      scrollToSection("your-progress");
      return;
    }
    if (primaryTarget) {
      void openOfferTarget(primaryTarget, detail.id);
      return;
    }
    scrollToSection("where-to-watch");
  }

  /**
   * The source that holds the saved progress. The session memory knows the
   * last resume in this run; the Continue list is the durable record, when the
   * title is in its recent window. A miss falls back to VixSrc, then Aether.
   */
  async function savedResumeSource(): Promise<string | null> {
    const remembered = recallResumeSource(detail.id);
    if (remembered) return remembered;
    try {
      const entries = await continueList({ includeCompleted: false, limit: 20 });
      return entries.find((entry) => entry.title.id === detail.id)?.sourceLabel ?? null;
    } catch {
      return null;
    }
  }

  /**
   * Resume from the saved position through the best available source. The
   * ranking is saved source, VixSrc, Aether, then the rest. A public domain
   * title plays from its built-in source. When nothing can play, the panel
   * says so instead of leaving a dead button.
   */
  async function resumePlayback(): Promise<void> {
    if (resumeStatus === "resolving") return;
    resumeNote = "";
    if (playable) {
      router.navigate(watchPath(detail.id));
      return;
    }
    if (!backend) {
      resumeNote = "Resume runs in the desktop app.";
      return;
    }
    if (pstreamTmdbId === null && enabledStremio === 0) {
      resumeNote = "This title has no TMDB id, so no source package can be asked.";
      return;
    }
    if (enabledPstream + enabledStremio === 0) {
      resumeNote = "No source package is enabled. Enable one in Sources.";
      return;
    }
    resumeStatus = "resolving";
    try {
      const saved = await savedResumeSource();
      const result = await resolveResumeSources(
        {
          titleId: detail.id,
          tmdbId: pstreamTmdbId,
          type: pstreamType,
          season: pstreamType === "series" ? stremioSeason : null,
          episode: pstreamType === "series" ? stremioEpisode : null,
          imdbId: pstreamImdbId,
        },
        {
          savedName: saved,
          limit: 1,
          onTrying: (label) => {
            resumeNote = `Checking ${label}...`;
          },
        },
      );
      const best = result.options[0];
      if (!best) {
        resumeNote =
          "No playable source found this title right now. Where to watch below has provider options.";
        return;
      }
      rememberResumeSource(detail.id, best.label);
      playResumeSource(detail.id, best);
    } catch {
      resumeNote = "Sources could not be checked. Try again.";
    } finally {
      resumeStatus = "idle";
    }
  }

  async function openSourcePage(): Promise<void> {
    try {
      const result = await playerSourceOpen(detail.id);
      const notice = browserTabRequestedNotice(
        result.displayHost,
        result.url,
        "The film plays in Marquee.",
      );
      app.showNotice({
        tone: "info",
        title: "Internet Archive",
        ...notice,
      });
    } catch (error) {
      app.showNotice({
        tone: "warning",
        title: "The item page could not open",
        body: describeApiError(error),
      });
    }
  }

  function openTile(tile: WatchTile): void {
    if (tile.target) {
      void openOfferTarget(tile.target, detail.id);
    }
  }

  function tileTitle(tile: WatchTile): string {
    return tile.target
      ? `${tile.target.label} (opens in your browser)`
      : tile.disabledNote ?? "No browser link yet.";
  }

  function isNextEpisode(episode: Episode): boolean {
    return (
      nextEpisode?.season === episode.season &&
      nextEpisode.number === episode.number
    );
  }

  function mediaMeta(): string {
    if (isSeries) {
      return `${seasonCount} ${pluralize(seasonCount, "season", "seasons")} · ${totalEpisodes} episodes`;
    }
    return detail.runtimeMin ? formatRuntime(detail.runtimeMin) : "Runtime TBA";
  }

  function episodeStill(episode: Episode): string {
    if (episode.stillPath) return thumbUrl(episode.stillPath);
    return detail.backdropPath ? thumbUrl(detail.backdropPath) : "";
  }
</script>

{#snippet resumeAction()}
  <button
    class="button-paper resume-action"
    type="button"
    disabled={resumeStatus === "resolving"}
    onclick={() => void resumePlayback()}
    title={playable
      ? `Resume ${detail.title} in Marquee`
      : "Find the best available source and resume from your saved position"}
  >
    <Icon name="play" size={15} />
    <span>{resumeStatus === "resolving" ? "Finding source..." : "Resume"}</span>
  </button>
{/snippet}

{#snippet resumeNoteLine()}
  {#if resumeNote}
    <p class="panel-note resume-note" role="status">{resumeNote}</p>
  {/if}
{/snippet}

<article class="detail-page">
  <div class="banner">
    <Artwork
      src={detail.backdropPath ? backdropUrl(detail.backdropPath) : ""}
      alt=""
      title={detail.title}
      accent={detail.accent}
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
          src={detailPosterUrl(detail.posterPath)}
          alt={`${detail.title} poster`}
          title={detail.title}
          accent={detail.accent}
          loading="eager"
        />
      </div>

      <div class="title-block">
        <p class="eyebrow">
          {detail.network || "Independent"} · {formatYearRange(detail.year, detail.endYear)} · {detail.genres.join(" · ")}
        </p>
        <h1>{detail.title}</h1>
        {#if detail.tagline}
          <p class="tagline">{detail.tagline}</p>
        {/if}
        <div class="meta">
          {#if playable}
            <span class="num">Internet Archive</span>
          {:else}
            <RatingBadge score={detail.score} size="meta" />
          {/if}
          <span class="sep" aria-hidden="true">·</span>
          <span class="num">{mediaMeta()}</span>
          {#if playable}
            <span class="pill">Public domain</span>
          {:else if detail.certification}
            <span class="pill">{detail.certification}</span>
          {/if}
          {#if isSeries && detail.avgEpisodeMin}
            <span class="num">{formatRuntime(detail.avgEpisodeMin)} / ep</span>
          {:else}
            <span class="kind">{kindLabel(detail.kind)}</span>
          {/if}
          {#if detail.stale}
            <span class="stale">Stale cache</span>
          {/if}
        </div>

        <div class="actions">
          {#if playable}
            <a
              class="button-paper"
              href={`#${watchPath(detail.id)}`}
              title={filmProgress ? `Resume ${detail.title}` : `Play ${detail.title}`}
              aria-label={filmProgress
                ? `Resume ${detail.title} in Marquee`
                : `Play ${detail.title} in Marquee`}
            >
              <Icon name="play" size={17} />
              <span>{filmProgress ? "Resume" : "Play"}</span>
            </a>
          {:else}
            <button
              class="button-paper"
              onclick={activatePrimary}
              title={hasHistory
                ? `${primaryLabel}. Jumps to your progress.`
                : primaryTarget
                  ? `${primaryLabel} (opens in your browser)`
                  : "Jump to availability"}
              aria-label={primaryAria}
            >
              <Icon name={hasHistory ? "play" : primaryTarget ? "external" : "info"} size={17} />
              <span>{primaryLabel}</span>
            </button>
          {/if}
          {#if nextEpisode}
            <button
              class="button-line next-shortcut"
              onclick={() => scrollToSection("episodes")}
              title={`Jump to ${formatEpisodeCode(nextEpisode.season, nextEpisode.number)}`}
              aria-label={`Jump to ${formatEpisodeCode(nextEpisode.season, nextEpisode.number)} ${nextEpisode.title}`}
            >
              <Icon name="arrow-right" size={15} />
              <span class="num">Next · {formatEpisodeCode(nextEpisode.season, nextEpisode.number)}</span>
            </button>
          {/if}
          <button
            class="button-glass detail-list"
            aria-pressed={inList}
            aria-label={inList ? `Remove ${detail.title} from My List` : `Add ${detail.title} to My List`}
            title={inList ? "In My List" : "Add to My List"}
            onclick={() => void app.toggleMyList(detail)}
          >
            <Icon name="bookmark" size={19} />
          </button>
        </div>
      </div>
    </header>

    <div class="cols">
      <div class="left">
        <section aria-labelledby="story-title">
          <h2 class="sec" id="story-title">Story</h2>
          <p class="synopsis">{detail.synopsis}</p>
          <div class="credits">
            <div>
              <b>{isSeries ? "Created by" : "Director"}</b>
              <span>{creators.join(", ") || "Not listed"}</span>
            </div>
            <div>
              <b>Starring</b>
              <span>{cast.join(", ") || "Not listed"}</span>
            </div>
            <div>
              <b>{isSeries ? "Network" : "Studio"}</b>
              <span>{detail.network || "Not listed"}</span>
            </div>
          </div>
        </section>

        {#if isSeries}
          <section id="your-progress" class="progress-panel" aria-labelledby="progress-title">
            <div class="progress-head">
              <h2 id="progress-title">Your progress</h2>
              <span class="frac num">{watchedCount} of {totalEpisodes} watched</span>
            </div>
            <div
              class="progress-bar"
              role="img"
              aria-label={`${watchedCount} of ${totalEpisodes} episodes watched`}
            >
              <i style:width="{watchedPercent}%"></i>
            </div>
            <div class="progress-actions">
              {@render resumeAction()}
              {#if nextEpisode}
                <button
                  class="button-line"
                  onclick={() => app.toggleEpisode(nextEpisode)}
                >
                  <Icon name="check" size={14} />
                  Mark {formatEpisodeCode(nextEpisode.season, nextEpisode.number)} watched
                </button>
              {/if}
              {#if episodesForSeason.length > 0}
                <button
                  class="button-line"
                  onclick={() =>
                    app.markSeason(detail.id, selectedSeason, episodesForSeason, !seasonWatched)}
                >
                  {seasonWatched ? `Mark season ${selectedSeason} unwatched` : `Mark season ${selectedSeason} watched`}
                </button>
              {/if}
            </div>
            {@render resumeNoteLine()}
            <p class="panel-note">
              {detail.demo
                ? "Watched state is kept by this demo session."
                : "Watched state is saved on this device."}
              Jellyfin and Plex sync arrives with the source clients.
            </p>
          </section>
        {:else if filmProgress}
          <section id="your-progress" class="progress-panel" aria-labelledby="film-progress-title">
            <div class="progress-head">
              <h2 id="film-progress-title">Your progress</h2>
              <span class="frac num">
                {filmProgress.positionMin} of {filmProgress.totalMin} min
              </span>
            </div>
            <div
              class="progress-bar"
              role="img"
              aria-label={`Watched ${filmProgress.positionMin} of ${filmProgress.totalMin} minutes`}
            >
              <i style:width="{positionPercent(filmProgress.positionMin, filmProgress.totalMin)}%"></i>
            </div>
            <div class="progress-actions">
              {#if filmProgress.positionMin < filmProgress.totalMin}
                {@render resumeAction()}
                <button class="button-line" onclick={() => app.markFilmWatched(detail)}>
                  <Icon name="check" size={14} />
                  Mark watched
                </button>
                <button
                  class="button-line"
                  onclick={() => app.setProgress(detail.id, 0, filmProgress.totalMin)}
                >
                  Clear progress
                </button>
                <span class="remaining num">
                  {formatRemaining(filmProgress.totalMin - filmProgress.positionMin)}
                </span>
              {:else}
                <button
                  class="button-line"
                  onclick={() => app.setProgress(detail.id, 0, filmProgress.totalMin)}
                >
                  Mark unwatched
                </button>
              {/if}
            </div>
            {@render resumeNoteLine()}
          </section>
        {/if}

        {#if isSeries}
          <section id="episodes" class="episodes" aria-labelledby="episodes-title">
            <h2 class="sec" id="episodes-title">Episodes</h2>
            {#if episodeStatus === "loading"}
              <p class="sec-sub" role="status">
                Loading season {selectedSeason} episodes...
              </p>
            {:else if episodeStatus === "error"}
              <p class="sec-sub">Season {selectedSeason} could not load.</p>
            {:else if episodesForSeason.length > 0}
              <p class="sec-sub">
                Season {selectedSeason} · {episodesForSeason.length} episodes ·
                {detail.demo ? "watched state is kept by this demo" : "watched state is saved locally"}
              </p>
            {:else}
              <p class="sec-sub">Season {selectedSeason} episodes.</p>
            {/if}

            <div class="seasons" role="group" aria-label="Season">
              {#each seasonNumbers as season (season)}
                <button
                  aria-pressed={selectedSeason === season}
                  onclick={() => selectSeason(season)}
                >
                  S{season}
                </button>
              {/each}
            </div>

            {#if episodeStatus === "error"}
              <DataNotice
                title="Episodes could not load"
                body={episodeError}
                actionLabel="Try again"
                onAction={retrySeason}
              />
            {:else if episodeStatus === "loading"}
              <div class="episode-loading" role="status">
                <span class="episode-skeleton"></span>
                <span class="episode-skeleton"></span>
                <span class="episode-skeleton"></span>
              </div>
            {:else if episodesForSeason.length > 0}
              <div class="episode-list">
                {#each episodesForSeason as episode (episode.number)}
                  {@const watched = app.isEpisodeWatched(detail.id, episode.season, episode.number)}
                  {@const isNext = isNextEpisode(episode)}
                  {@const rowKey = episodeKey(episode.season, episode.number)}
                  {@const resolving = autoplayRow === rowKey}
                  {@const noSource = autoplayEmpty === rowKey}
                  {@const selected = requestedEpisode?.season === episode.season && requestedEpisode?.number === episode.number}
                  <div
                    class="episode"
                    class:next={isNext}
                    class:selected
                  >
                    <button
                      class="ep-select"
                      type="button"
                      aria-current={selected ? "true" : undefined}
                      aria-label={`Show sources for ${formatEpisodeCode(episode.season, episode.number)} ${episode.title}`}
                      title="Select this episode and load its sources below"
                      onclick={() => selectEpisode(episode)}
                    >
                      <span class="still">
                        <Artwork
                          src={episodeStill(episode)}
                          alt=""
                          title={episode.title}
                          accent={detail.accent}
                          objectPosition="center 42%"
                        />
                        <span class="ep-code num">
                          {formatEpisodeCode(episode.season, episode.number)}
                        </span>
                        {#if isNext}
                          <span class="up-next">UP NEXT</span>
                        {/if}
                      </span>
                      <span class="ep-copy">
                        <span class="ep-title">{episode.title}</span>
                        <span class="ep-meta num">
                          {#if episode.airDate}{episode.airDate}{:else}Season {episode.season}{/if}
                          {#if episode.runtimeMin} · {formatRuntime(episode.runtimeMin)}{/if}
                        </span>
                        <span class="ep-state" class:watched>
                          {#if watched}
                            <Icon name="check" size={12} />
                            Watched
                          {:else}
                            <span class="dot" aria-hidden="true"></span>
                            Unwatched
                          {/if}
                        </span>
                      </span>
                    </button>
                    <div class="ep-play">
                      <button
                        class="ep-play-btn"
                        type="button"
                        disabled={!canQuerySources || resolving}
                        aria-label={resolving
                          ? `Resolving sources for ${formatEpisodeCode(episode.season, episode.number)} ${episode.title}`
                          : `Play ${formatEpisodeCode(episode.season, episode.number)} ${episode.title} in Marquee`}
                        title={canQuerySources
                          ? `Play ${formatEpisodeCode(episode.season, episode.number)} from your enabled source packages.`
                          : sourceDisabledReason}
                        onclick={() => playEpisode(episode)}
                      >
                        {#if resolving}
                          <span class="ep-spinner" aria-hidden="true"></span>
                          <span>Resolving</span>
                        {:else}
                          <Icon name="play" size={14} />
                          <span>Play</span>
                        {/if}
                      </button>
                      {#if !canQuerySources}
                        <span class="ep-play-note">{sourceDisabledReason}</span>
                      {:else if noSource}
                        <span class="ep-play-note" role="status">No source is working for this episode right now</span>
                      {/if}
                    </div>
                    <button
                      class="watch-toggle"
                      aria-pressed={watched}
                      aria-label={watched
                        ? `Mark ${formatEpisodeCode(episode.season, episode.number)} ${episode.title} unwatched`
                        : `Mark ${formatEpisodeCode(episode.season, episode.number)} ${episode.title} watched`}
                      onclick={() => app.toggleEpisode(episode)}
                    >
                      <Icon name={watched ? "check" : "plus"} size={14} />
                      <span>{watched ? "Watched" : "Mark watched"}</span>
                    </button>
                  </div>
                {/each}
              </div>
            {:else}
              <div class="episode-empty">
                <span class="empty-icon"><Icon name="info" size={20} /></span>
                <div>
                  <h3>No episodes for this season</h3>
                  <p>
                    {detail.demo
                      ? "This demo title has no episode index. Breaking Bad is the full series example."
                      : "TMDB has no episode list for this season yet."}
                  </p>
                </div>
              </div>
            {/if}
          </section>
        {/if}

        <section id="where-to-watch" class="watch" aria-labelledby="watch-title">
          <h2 class="sec" id="watch-title">Where to watch</h2>
          <p class="sec-sub">
            {#if playable}
              A built-in public-domain source, streamed by Marquee. No account or purchase.
            {:else if detail.demo}
              Demo availability. Tiles open the JustWatch watch page; no account, price or quality is implied.
            {:else}
              Availability by JustWatch. Tiles open a provider page or watch page in your browser; Marquee never plays paid services.
            {/if}
          </p>
          {#if playable}
            <div class="public-domain">
              <div class="pd-head">
                <span class="pd-mark">Public domain</span>
                <span class="pd-source">Internet Archive</span>
              </div>
              <p>
                The film is public domain in the United States under the Public
                Domain Mark 1.0. Marquee streams it directly from the Internet
                Archive item; nothing is rented or purchased.
              </p>
              <div class="pd-actions">
                <a class="button-paper" href={`#${watchPath(detail.id)}`}>
                  <Icon name="play" size={17} />
                  <span>Play in Marquee</span>
                </a>
                <button class="button-line" onclick={() => void openSourcePage()}>
                  <Icon name="external" size={15} />
                  <span>Internet Archive item</span>
                </button>
              </div>
              <p class="pd-note">
                Source: archive.org/details/night-of-the-living-dead-1968_202508
                · Public Domain Mark 1.0
              </p>
            </div>
          {:else}
            <div class="watch-groups">
              <div class="watch-group">
                <h3 class="watch-group-title">Your servers</h3>
                {#if serverTiles.length > 0}
                  <div class="watch-row">
                    {#each serverTiles as tile (tile.id)}
                      <button
                        class="watch-tile"
                        class:best={tile.id === bestTileId}
                        type="button"
                        disabled={!tile.target}
                        aria-label={watchTileLabel(tile, detail.title)}
                        title={tileTitle(tile)}
                        onclick={() => openTile(tile)}
                      >
                        <span class="watch-box">
                          <ProviderMark provider={tile.provider} height={24} />
                          {#if tile.target}
                            <span class="watch-open" aria-hidden="true">
                              <Icon name="external" size={12} />
                            </span>
                          {/if}
                        </span>
                        <span class="watch-label">
                          <b>{tile.typeLabel}</b>
                          {#if tile.priceLabel}<span>{tile.priceLabel}</span>{/if}
                          {#if tile.quality}<span>{tile.quality}</span>{/if}
                          {#if tile.demo}<span class="demo-tag">Demo</span>{/if}
                        </span>
                        {#if !tile.target && tile.disabledNote}
                          <span class="watch-note">{tile.disabledNote}</span>
                        {/if}
                      </button>
                    {/each}
                  </div>
                {:else}
                  <p class="panel-note">
                    No Jellyfin or Plex item is linked to this title yet. Connect a server in Settings to play your library here.
                  </p>
                {/if}
              </div>

              <div class="watch-group">
                <h3 class="watch-group-title">Your extensions</h3>
                {#if !backend}
                  <p class="panel-note">
                    Preview data. The desktop app queries your enabled Stremio addons and P-Stream extensions for this title. Disabled packages are never queried.
                  </p>
                {:else if isSeries}
                  <p class="panel-note num">
                    Querying season {stremioSeason} episode {stremioEpisode}. Change the season above to check another episode.
                  </p>
                {/if}
                <StremioStreams titleId={detail.id} season={stremioSeason} episode={stremioEpisode} />
                <h4 class="watch-subgroup-title">P-Stream and Aether</h4>
                <PstreamStreams
                  titleId={detail.id}
                  tmdbId={pstreamTmdbId}
                  mediaType={pstreamType}
                  season={stremioSeason}
                  episode={stremioEpisode}
                  imdbId={pstreamImdbId}
                  {autoplayToken}
                  onAutoplaySettled={handleAutoplaySettled}
                />
              </div>

              <div class="watch-group">
                <h3 class="watch-group-title">Official handoffs</h3>
                {#if officialGroups.length > 0}
                  {#each officialGroups as group (group.key)}
                    <div class="watch-subgroup">
                      <h4 class="watch-subgroup-title">{group.label}</h4>
                      <div class="watch-row">
                        {#each group.tiles as tile (tile.id)}
                          <button
                            class="offer-tile"
                            class:best={tile.id === bestTileId}
                            type="button"
                            disabled={!tile.target}
                            aria-label={watchTileLabel(tile, detail.title)}
                            title={tileTitle(tile)}
                            onclick={() => openTile(tile)}
                          >
                            <span class="offer-logo">
                              <ProviderMark
                                provider={tile.provider}
                                height={24}
                                fallback="monogram"
                              />
                            </span>
                            {#if tile.target}
                              <span class="offer-open" aria-hidden="true">
                                <Icon name="external" size={12} />
                              </span>
                            {/if}
                            <span class="offer-name">
                              {providerDisplayName(tile.provider)}
                            </span>
                            <span class="offer-meta">
                              <span class="offer-type">{tile.typeLabel}</span>
                              {#if tile.priceLabel}<span>{tile.priceLabel}</span>{/if}
                              {#if tile.quality}<span>{tile.quality}</span>{/if}
                              {#if tile.demo}<span class="offer-demo">Demo</span>{/if}
                            </span>
                            {#if !tile.target && tile.disabledNote}
                              <span class="offer-note">{tile.disabledNote}</span>
                            {/if}
                          </button>
                        {/each}
                      </div>
                    </div>
                  {/each}
                  <p class="panel-note watch-footnote">
                    Paid tiles use Search on service. Links open in your browser. This is a handoff, not playback.
                  </p>
                {:else}
                  <div class="episode-empty">
                    <span class="empty-icon"><Icon name="info" size={20} /></span>
                    <div>
                      <h3>No availability in this region</h3>
                      <p>Switch region in Settings to check another country.</p>
                    </div>
                  </div>
                {/if}
              </div>
            </div>
          {/if}
        </section>
      </div>

      <aside class="right" aria-label="Title facts">
        <section class="fact-panel">
          <h2>Details</h2>
          <div class="fact"><span>Status</span><span>{detail.status || "Unknown"}</span></div>
          <div class="fact">
            <span>{isSeries ? "Seasons" : "Runtime"}</span>
            <span class="num">
              {#if isSeries}
                {seasonCount} · {totalEpisodes} episodes
              {:else}
                {detail.runtimeMin ? formatRuntime(detail.runtimeMin) : "TBA"}
              {/if}
            </span>
          </div>
          <div class="fact"><span>Genres</span><span>{detail.genres.join(" · ") || "Not listed"}</span></div>
          {#if playable}
            <div class="fact"><span>Source</span><span>Internet Archive</span></div>
            <div class="fact"><span>License</span><span>Public Domain Mark 1.0</span></div>
          {:else}
            <div class="fact">
              <span>Rating</span>
              <span class="num rating-fact">
                <RatingBadge score={detail.score} />
                <span>{formatCount(detail.votes)} votes</span>
              </span>
            </div>
          {/if}
          {#if externalLabel}
            <div class="fact"><span>External ids</span><span>{externalLabel}</span></div>
          {/if}
          {#if trailer}
            <div class="fact"><span>Trailer</span><span>{trailer.name}</span></div>
          {/if}
          <div class="fact">
            <span>Tracking</span>
            <span>{inList ? "My List" : "Not in My List"}{#if isSeries} · {watchedCount}/{totalEpisodes}{/if}</span>
          </div>
        </section>

        <section class="fact-panel">
          <h2>More like this</h2>
          {#if moreTitles.length > 0}
            <div class="more-row">
              {#each moreTitles as item (item.id)}
                <a class="more-card" href={`#/detail/${encodeURIComponent(item.id)}`}>
                  <span class="more-art">
                    <Artwork
                      src={posterUrl(item.posterPath)}
                      alt={`${item.title} poster`}
                      title={item.title}
                      accent={item.accent}
                    />
                  </span>
                  <span class="more-name">{item.title}</span>
                </a>
              {/each}
            </div>
          {:else}
            <p class="more-empty">No recommendations yet.</p>
          {/if}
        </section>
      </aside>
    </div>

    <AttributionFooter flush />
  </div>
</article>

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
    background: linear-gradient(160deg, #3a2b14, #1e1710);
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

  .tagline {
    max-width: 620px;
    margin-bottom: 8px;
    color: var(--ink-2);
    font-size: 15px;
    font-style: italic;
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

  .kind {
    color: var(--muted);
  }

  .stale {
    padding: 2px 8px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    color: var(--muted);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.06em;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    align-items: center;
    margin-top: 16px;
  }

  .next-shortcut {
    min-height: 44px;
    border-radius: 12px;
  }

  .detail-list[aria-pressed="true"] {
    border-color: var(--ink-2);
    background: rgb(247 239 227 / 0.14);
  }

  .detail-list[aria-pressed="true"] :global(svg path) {
    fill: currentColor;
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

  .progress-panel {
    margin-top: 18px;
    padding: 16px 18px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--panel);
    scroll-margin-top: 64px;
  }

  .resume-action {
    min-height: 34px;
    padding: 5px 14px;
    font-size: 13px;
  }

  .resume-action:disabled {
    opacity: 0.6;
    cursor: default;
    transform: none;
  }

  .resume-note {
    color: var(--ink-2);
  }

  .progress-head {
    display: flex;
    align-items: baseline;
    gap: 12px;
  }

  .progress-head h2 {
    font-size: 15px;
    font-weight: 600;
  }

  .frac {
    margin-left: auto;
    color: var(--muted);
    font-size: 13px;
  }

  .progress-bar {
    height: 3px;
    margin: 12px 0 4px;
    overflow: hidden;
    border-radius: 3px;
    background: rgb(247 239 227 / 0.14);
  }

  .progress-bar i {
    display: block;
    height: 100%;
    border-radius: 3px;
    background: var(--ember);
  }

  .progress-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    margin-top: 12px;
  }

  .remaining {
    margin-left: auto;
    color: var(--ink-2);
    font-size: 13px;
  }

  .panel-note {
    margin-top: 10px;
    color: var(--muted);
    font-size: 13px;
  }

  .episodes,
  .watch {
    scroll-margin-top: 64px;
  }

  .seasons {
    display: flex;
    gap: 8px;
    margin-bottom: 6px;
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

  .episode.next {
    border-color: var(--line-strong);
    background: rgb(247 239 227 / 0.045);
  }

  .episode.selected {
    border-color: rgb(245 165 36 / 0.46);
    background: rgb(245 165 36 / 0.06);
  }

  .ep-select {
    display: flex;
    flex: 1;
    gap: 14px;
    align-items: center;
    min-width: 0;
    padding: 0;
    border: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }

  .ep-select:focus-visible {
    border-radius: 8px;
    outline: 2px solid var(--ember);
    outline-offset: 4px;
  }

  .still {
    position: relative;
    flex: none;
    width: 150px;
    aspect-ratio: 16 / 9;
    overflow: hidden;
    border-radius: var(--radius-art);
    background: linear-gradient(135deg, #3a2b14, #1e1710);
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

  .up-next {
    position: absolute;
    top: 6px;
    left: 6px;
    padding: 2px 6px;
    border-radius: 5px;
    background: var(--ink);
    color: var(--bg);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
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

  .ep-state {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin-top: 4px;
    color: var(--muted);
    font-size: 13px;
  }

  .ep-state.watched {
    color: var(--ink-2);
  }

  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--muted);
  }

  .watch-toggle {
    display: inline-flex;
    flex: none;
    align-items: center;
    gap: 5px;
    padding: 6px 10px;
    border: 1px solid transparent;
    border-radius: 8px;
    color: var(--muted);
    font-size: 13px;
    font-weight: 600;
    transition:
      border-color 150ms ease-out,
      color 150ms ease-out;
  }

  .watch-toggle:hover,
  .watch-toggle[aria-pressed="true"] {
    border-color: var(--line-strong);
    color: var(--ink);
  }

  .ep-play {
    display: flex;
    flex: none;
    flex-direction: column;
    align-items: center;
    gap: 4px;
    max-width: 156px;
  }

  .ep-play-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    min-height: 36px;
    padding: 6px 12px;
    border: 1px solid var(--line-strong);
    border-radius: 8px;
    color: var(--ink);
    font-size: 13px;
    font-weight: 600;
    transition:
      border-color 150ms ease-out,
      background-color 150ms ease-out;
  }

  .ep-play-btn:not(:disabled):hover,
  .ep-play-btn:not(:disabled):focus-visible {
    border-color: var(--ember);
    background: rgb(245 165 36 / 0.1);
  }

  .ep-play-btn:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .ep-play-note {
    color: var(--muted);
    font-size: 10px;
    line-height: 1.3;
    text-align: center;
  }

  .ep-spinner {
    width: 12px;
    height: 12px;
    border: 2px solid var(--line-strong);
    border-top-color: var(--ember);
    border-radius: 50%;
    animation: ep-spin 900ms linear infinite;
  }

  @keyframes ep-spin {
    to {
      transform: rotate(360deg);
    }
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

  .episode-loading {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 8px;
  }

  .episode-skeleton {
    display: block;
    height: 64px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--panel);
  }

  .public-domain {
    max-width: 640px;
    padding: 18px 20px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background:
      radial-gradient(90% 120% at 8% 0%, rgb(245 165 36 / 0.09), transparent 62%),
      var(--panel);
  }

  .pd-head {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .pd-mark {
    padding: 3px 8px;
    border: 1px solid rgb(232 196 122 / 0.42);
    border-radius: 20px;
    color: var(--champagne);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .pd-source {
    color: var(--muted);
    font-size: 13px;
    font-weight: 600;
  }

  .public-domain p {
    margin-top: 10px;
    color: var(--ink-2);
    font-size: 14px;
    line-height: 1.6;
  }

  .pd-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    margin-top: 14px;
  }

  .public-domain .pd-note {
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .watch-groups {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .watch-group-title {
    margin: 12px 0 8px;
    color: var(--muted);
    font-family: var(--font-ui);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.14em;
    text-transform: uppercase;
  }

  .watch-group:first-child .watch-group-title {
    margin-top: 0;
  }

  .watch-subgroup {
    margin-top: 8px;
  }

  .watch-subgroup-title {
    margin: 8px 0 6px;
    color: var(--muted);
    font-family: var(--font-ui);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .watch-row {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
  }

  .watch-tile {
    width: 132px;
    padding: 0;
    border: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }

  .watch-tile:disabled {
    cursor: default;
    opacity: 0.62;
  }

  .watch-box {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    height: 64px;
    padding: 0 8px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--panel);
    /* The resting tile inverts the mark to white, exactly like the source
       strip: a dark original such as Apple TV+ is unreadable on the dark tile.
       Hover and keyboard focus lift onto a light tile and show the original
       colours instead. */
    --provider-filter: brightness(0) invert(1);
    --provider-opacity: 0.92;
    --provider-label: var(--ink-2);
    transition:
      border-color 150ms ease-out,
      background-color 150ms ease-out;
  }

  .watch-tile:not(:disabled):hover .watch-box,
  .watch-tile:not(:disabled):focus-within .watch-box {
    border-color: #ddd0bb;
    background: #f7efe3;
    --provider-filter: none;
    --provider-opacity: 1;
    --provider-label: #171209;
  }

  .watch-tile.best .watch-box {
    border-color: var(--ember);
  }

  /* The best tile keeps its ember border on the light hover tile, in the
     deeper tone that still reads on cream. */
  .watch-tile.best:not(:disabled):hover .watch-box,
  .watch-tile.best:not(:disabled):focus-within .watch-box {
    border-color: var(--ember-deep);
  }

  .watch-open {
    position: absolute;
    top: 6px;
    right: 6px;
    display: grid;
    place-items: center;
    color: var(--muted);
  }

  .watch-tile:not(:disabled):hover .watch-open,
  .watch-tile:not(:disabled):focus-within .watch-open {
    color: #171209;
  }

  .watch-label {
    display: block;
    margin-top: 6px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.35;
  }

  .watch-label b {
    display: block;
    color: var(--ink-2);
    font-weight: 600;
  }

  .watch-label > span {
    display: block;
    margin-top: 2px;
    color: var(--muted);
    font-size: 12px;
  }

  .watch-label .demo-tag {
    display: inline-block;
    margin-top: 4px;
    padding: 0 5px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  /* Official handoff cards. A dark panel at rest, the mark centred above the
     provider name, and the monetization word as a secondary label. The card
     never becomes an empty box: the name stays when a logo has no source or
     fails to load. */
  .offer-tile {
    position: relative;
    display: flex;
    flex-direction: column;
    width: 148px;
    min-height: 128px;
    padding: 14px 12px 12px;
    border: 1px solid var(--line);
    border-radius: var(--radius-art);
    background: var(--panel);
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
    --provider-max-width: 96px;
    --provider-filter: brightness(0) invert(1);
    --provider-opacity: 0.9;
    --provider-label: var(--ink-2);
    transition:
      border-color 150ms ease-out,
      background-color 150ms ease-out,
      transform 150ms ease-out;
  }

  .offer-tile:not(:disabled):hover,
  .offer-tile:not(:disabled):focus-visible {
    border-color: var(--line-bright);
    background: var(--raised);
    transform: translateY(-2px);
    --provider-opacity: 1;
  }

  .offer-tile.best {
    border-color: var(--ember);
  }

  .offer-tile.best:not(:disabled):hover,
  .offer-tile.best:not(:disabled):focus-visible {
    border-color: var(--ember-2);
  }

  .offer-tile:disabled {
    cursor: default;
    opacity: 0.55;
  }

  .offer-logo {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 44px;
    padding: 0 14px;
  }

  .offer-open {
    position: absolute;
    top: 10px;
    right: 10px;
    display: grid;
    place-items: center;
    color: var(--muted);
  }

  .offer-tile:not(:disabled):hover .offer-open,
  .offer-tile:not(:disabled):focus-visible .offer-open {
    color: var(--ink);
  }

  .offer-name {
    display: block;
    overflow: hidden;
    margin-top: 8px;
    color: var(--ink);
    font-size: 13px;
    font-weight: 600;
    line-height: 1.25;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .offer-meta {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 8px;
    margin-top: 3px;
    color: var(--muted);
    font-size: 11px;
    line-height: 1.35;
  }

  .offer-type {
    color: var(--ink-2);
    font-weight: 600;
  }

  .offer-demo {
    padding: 0 5px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .offer-note {
    display: block;
    margin-top: 5px;
    color: var(--muted);
    font-size: 10px;
    line-height: 1.35;
  }

  .watch-note {
    display: block;
    margin-top: 5px;
    color: var(--muted);
    font-size: 11px;
    line-height: 1.4;
  }

  .watch-footnote {
    margin-top: 12px;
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

  .rating-fact {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
  }

  .more-row {
    display: flex;
    gap: 12px;
  }

  .more-card {
    flex: none;
    width: 80px;
  }

  .more-art {
    display: block;
    aspect-ratio: 2 / 3;
    overflow: hidden;
    border-radius: var(--radius-art);
    background: linear-gradient(160deg, #3a2b14, #1e1710);
    --fallback-size: 12px;
    --art-scale: 1;
    transition: transform 150ms ease-out;
  }

  .more-card:hover .more-art,
  .more-card:focus-visible .more-art {
    transform: translateY(-2px);
    --art-scale: 1.02;
  }

  .more-name {
    display: block;
    margin-top: 6px;
    overflow: hidden;
    color: var(--ink-2);
    font-size: 13px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .more-empty {
    color: var(--muted);
    font-size: 13px;
  }

  @media (prefers-reduced-motion: reduce) {
    .offer-tile {
      transition: none;
    }

    .offer-tile:not(:disabled):hover,
    .offer-tile:not(:disabled):focus-visible {
      transform: none;
    }

    .ep-spinner {
      animation: none;
      border-top-color: var(--muted);
    }
  }

  @media (max-width: 1240px) {
    .right {
      width: 260px;
    }

    .watch-tile {
      width: 120px;
    }

    .offer-tile {
      width: 136px;
    }

    h1 {
      font-size: 48px;
    }
  }
</style>
