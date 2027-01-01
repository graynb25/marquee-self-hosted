import {
  bootstrap,
  describeApiError,
  historyClear,
  historyList,
  libraryList,
  libraryRemove,
  libraryUpsert,
  mediaServerList,
  progressSet,
  setDemoCatalogueOverride,
  setDemoJellyfinState,
  setDemoPlexState,
  settingsUpdate,
  toCatalogueHistoryEntry,
  toCatalogueLibraryEntry,
  type AppSettings,
  type Bootstrap,
  type CatalogueHistoryEntry,
  type CatalogueLibraryEntry,
  type CatalogueTitle,
  type DemoJellyfinState,
  type DemoPlexState,
  type DefaultQuality,
  type LibraryStatus,
  type MediaServerSummary,
  type ProgressSummary,
  NO_TMDB_KEY,
  type TmdbKeyStatus,
} from "../api";
import { catalogue } from "../data/catalogue.svelte";
import { isWebBackend } from "../ipc";
import type { BrowserTabLink } from "../open-tab";
import { keyResultAnnouncement } from "../tmdb-key-copy";
import { demoProfile, episodeKey, resumeSeeds } from "../data/demo";
import {
  clearPlaybackProgress,
  savePlaybackProgress,
  savedPlaybackEntries,
} from "../player/progress";
import { isBuiltinPlayableTitle } from "../player/sources";
import type {
  Episode,
  HistoryEntry,
  PlaybackProgress,
  ProviderId,
  ServiceState,
  Title,
} from "../types";

const PROVIDER_IDS: readonly ProviderId[] = [
  "netflix",
  "prime-video",
  "disney-plus",
  "max",
  "hulu",
  "paramount-plus",
  "apple-tv-plus",
  "peacock",
  "crunchyroll",
  "jellyfin",
  "plex",
];

function isProviderId(value: string): value is ProviderId {
  return (PROVIDER_IDS as readonly string[]).includes(value);
}

function progressFromSeeds(): Record<string, PlaybackProgress> {
  const result: Record<string, PlaybackProgress> = {};
  for (const seed of resumeSeeds) {
    result[seed.titleId] = {
      positionMin: seed.positionMin,
      totalMin: seed.totalMin,
    };
  }
  for (const saved of savedPlaybackEntries()) {
    if (!isBuiltinPlayableTitle(saved.titleId) || saved.durationSec <= 0) continue;
    result[saved.titleId] = {
      positionMin: Math.round(saved.positionSec / 60),
      totalMin: Math.round(saved.durationSec / 60),
    };
  }
  return result;
}

function progressToPlayback(progress: ProgressSummary): PlaybackProgress {
  return {
    positionMin: Math.round(progress.positionSec / 60),
    totalMin: Math.round(progress.durationSec / 60),
  };
}

function progressFromTitle(title: Title): ProgressSummary | undefined {
  return (title as CatalogueTitle).progress;
}

function libraryStatusFor(title: Title): LibraryStatus {
  return progressFromTitle(title) ? "watching" : "planned";
}

export interface AppNotice {
  title: string;
  body: string;
  tone: "info" | "warning" | "error";
  link?: BrowserTabLink;
}

class AppStore {
  myList = $state<string[]>([]);
  subscribed = $state<ProviderId[]>([...demoProfile.subscribed]);
  localConnected = $state<ProviderId[]>([...demoProfile.localConnected]);
  activeSource = $state<ProviderId | "all">("all");
  progress = $state<Record<string, PlaybackProgress>>(progressFromSeeds());
  watchedEpisodes = $state<string[]>([...demoProfile.watchedEpisodes]);
  history = $state<HistoryEntry[]>([...demoProfile.history]);
  region = $state("US");
  language = $state("en-US");
  defaultQuality = $state<DefaultQuality>("auto");
  onboardingComplete = $state(false);
  sidebarPromoDismissed = $state(false);
  paletteOpen = $state(false);
  announcement = $state("");
  notice = $state<AppNotice | null>(null);

  bootstrapState = $state<"idle" | "loading" | "ready" | "error">("idle");
  demo = $state(true);
  isOwner = $state(false);
  tmdbKey = $state<TmdbKeyStatus>(NO_TMDB_KEY);
  settings = $state<AppSettings | null>(null);
  appVersion = $state(__APP_VERSION__);
  schemaVersion = $state(0);
  runtimeError = $state("");
  catalogueEpoch = $state(0);
  mediaServers = $state<MediaServerSummary[]>([]);
  jellyfinEpoch = $state(0);
  plexEpoch = $state(0);

  libraryEntries = $state<CatalogueLibraryEntry[]>([]);
  libraryState = $state<"idle" | "loading" | "ready" | "error">("idle");
  libraryError = $state("");
  historyEntries = $state<CatalogueHistoryEntry[]>([]);
  historyState = $state<"idle" | "loading" | "ready" | "error">("idle");
  historyError = $state("");

  private bootstrapPromise: Promise<void> | null = null;
  private libraryPromise: Promise<void> | null = null;
  private libraryEpoch = 0;
  private historyPromise: Promise<void> | null = null;
  private sourcesQueue: Promise<void> = Promise.resolve();
  private demoOverride = false;
  private noticeTimer: number | null = null;

  get myListCount(): number {
    if (this.bootstrapState !== "ready") return 0;
    if (this.demo) return this.myList.length;
    return this.libraryState === "ready" ? this.libraryEntries.length : 0;
  }

  get subscribedCount(): number {
    return this.subscribed.length;
  }

  get localCount(): number {
    return (
      this.localConnected.length +
      (this.jellyfinConnected ? 1 : 0) +
      (this.plexConnected ? 1 : 0)
    );
  }

  get hasSources(): boolean {
    return this.subscribed.length + this.localCount > 0;
  }

  get jellyfinConnected(): boolean {
    return this.mediaServers.some(
      (server) => server.kind === "jellyfin" && server.tokenPresent,
    );
  }

  get jellyfinServer(): MediaServerSummary | undefined {
    return this.mediaServers.find(
      (server) => server.kind === "jellyfin" && server.tokenPresent,
    );
  }

  get plexConnected(): boolean {
    return this.mediaServers.some(
      (server) => server.kind === "plex" && server.tokenPresent,
    );
  }

  get plexServer(): MediaServerSummary | undefined {
    return this.mediaServers.find(
      (server) => server.kind === "plex" && server.tokenPresent,
    );
  }

  get jellyfinServerCount(): number {
    return this.mediaServers.filter((server) => server.kind === "jellyfin")
      .length;
  }

  get plexServerCount(): number {
    return this.mediaServers.filter((server) => server.kind === "plex").length;
  }

  get liveData(): boolean {
    return !this.demo;
  }

  sourceState(id: ProviderId): ServiceState {
    if (id === "jellyfin" && this.jellyfinConnected) return "local";
    if (id === "plex" && this.plexConnected) return "local";
    if (this.localConnected.includes(id)) return "local";
    if (this.subscribed.includes(id)) return "subscribed";
    return "none";
  }

  isInMyList(titleId: string): boolean {
    return this.myList.includes(titleId);
  }

  async initRuntime(): Promise<void> {
    if (this.bootstrapState === "ready") return;
    if (this.bootstrapPromise) return this.bootstrapPromise;
    this.bootstrapPromise = this.loadBootstrap().finally(() => {
      this.bootstrapPromise = null;
    });
    return this.bootstrapPromise;
  }

  async refreshLibrary(force = false): Promise<void> {
    await this.initRuntime();
    if (this.demo) {
      this.libraryState = "ready";
      this.libraryError = "";
      return;
    }
    if (this.libraryPromise && !force) {
      return this.libraryPromise;
    }
    this.libraryPromise = this.loadLibrary().finally(() => {
      this.libraryPromise = null;
    });
    return this.libraryPromise;
  }

  async refreshHistory(force = false): Promise<void> {
    await this.initRuntime();
    if (this.demo) {
      this.historyState = "ready";
      this.historyError = "";
      return;
    }
    if (this.historyPromise && !force) {
      return this.historyPromise;
    }
    this.historyPromise = this.loadHistory().finally(() => {
      this.historyPromise = null;
    });
    return this.historyPromise;
  }

  async toggleMyList(title: Title): Promise<void> {
    const wasInList = this.isInMyList(title.id);
    const previousList = this.myList;
    const previousEntries = this.libraryEntries;
    const progress = progressFromTitle(title);
    const now = Math.floor(Date.now() / 1000);

    if (wasInList) {
      this.myList = this.myList.filter((id) => id !== title.id);
      this.libraryEntries = this.libraryEntries.filter(
        (entry) => entry.titleId !== title.id,
      );
      this.announce(`${title.title} removed from My List`);
    } else {
      this.myList = [...this.myList, title.id];
      const catalogueTitle: CatalogueTitle = {
        ...title,
        inLibrary: true,
        progress,
      };
      this.libraryEntries = [
        {
          titleId: title.id,
          status: libraryStatusFor(title),
          rating: null,
          favorite: false,
          notes: null,
          addedAt: now,
          updatedAt: now,
          lastActivityAt: progress ? now : null,
          title: catalogueTitle,
          progress,
        },
        ...this.libraryEntries,
      ];
      this.announce(`${title.title} added to My List`);
    }

    if (this.demo || isBuiltinPlayableTitle(title.id)) return;

    try {
      if (wasInList) {
        await libraryRemove(title.id);
      } else {
        const saved = await libraryUpsert({
          titleId: title.id,
          status: libraryStatusFor(title),
        });
        const entry = toCatalogueLibraryEntry(saved);
        this.libraryEntries = this.libraryEntries.map((current) =>
          current.titleId === entry.titleId ? entry : current,
        );
      }
    } catch (error) {
      this.myList = previousList;
      this.libraryEntries = previousEntries;
      this.announce(`Could not update My List. ${describeApiError(error)}`);
    }
  }

  setSourceFilter(id: ProviderId | "all"): void {
    this.activeSource = id;
  }

  toggleSubscribed(id: ProviderId): void {
    const previousSubscribed = this.subscribed;
    const previousLocal = this.localConnected;
    if (this.subscribed.includes(id)) {
      this.subscribed = this.subscribed.filter((value) => value !== id);
    } else {
      this.subscribed = [...this.subscribed, id];
    }
    if (this.activeSource === id && this.sourceState(id) === "none") {
      this.activeSource = "all";
    }
    this.persistSources(previousSubscribed, previousLocal);
  }

  toggleLocal(id: ProviderId): void {
    const previousSubscribed = this.subscribed;
    const previousLocal = this.localConnected;
    if (this.localConnected.includes(id)) {
      this.localConnected = this.localConnected.filter((value) => value !== id);
    } else {
      this.localConnected = [...this.localConnected, id];
    }
    if (this.activeSource === id && this.sourceState(id) === "none") {
      this.activeSource = "all";
    }
    this.persistSources(previousSubscribed, previousLocal);
  }

  clearSources(): void {
    const previousSubscribed = this.subscribed;
    const previousLocal = this.localConnected;
    this.subscribed = [];
    this.localConnected = [];
    this.activeSource = "all";
    this.announce("Sources cleared");
    this.persistSources(previousSubscribed, previousLocal);
  }

  restoreDemoSources(): void {
    const previousSubscribed = this.subscribed;
    const previousLocal = this.localConnected;
    this.subscribed = [...demoProfile.subscribed];
    this.localConnected = [...demoProfile.localConnected];
    this.activeSource = "all";
    if (isWebBackend()) {
      // Local, labelled demo state only. Sample subscriptions must not be
      // written into the user's real server settings through settings_update.
      this.useDemoCatalogue();
      this.announce(
        "Demo sources restored locally. Your saved settings were not changed.",
      );
      return;
    }
    this.announce("Demo sources restored");
    this.persistSources(previousSubscribed, previousLocal);
  }

  async setRegion(region: string): Promise<void> {
    const previous = this.region;
    if (region === previous) return;
    this.region = region;
    try {
      const settings = await settingsUpdate({ region });
      this.settings = settings;
      this.region = settings.region;
      this.catalogueEpoch += 1;
      catalogue.reset();
      void catalogue.load(true);
      this.announce(`Region set to ${settings.region}`);
    } catch (error) {
      this.region = previous;
      this.announce(`Could not save region. ${describeApiError(error)}`);
    }
  }

  async setDefaultQuality(value: DefaultQuality): Promise<void> {
    const previous = this.defaultQuality;
    if (value === previous) return;
    this.defaultQuality = value;
    try {
      const settings = await settingsUpdate({ defaultQuality: value });
      this.settings = settings;
      this.defaultQuality = settings.defaultQuality;
      this.announce(
        settings.defaultQuality === "auto"
          ? "Default quality set to Auto"
          : `Default quality set to ${settings.defaultQuality}`,
      );
    } catch (error) {
      this.defaultQuality = previous;
      this.announce(`Could not save quality. ${describeApiError(error)}`);
    }
  }

  async setOnboardingComplete(value: boolean): Promise<void> {
    const previous = this.onboardingComplete;
    this.onboardingComplete = value;
    try {
      const settings = await settingsUpdate({ onboardingComplete: value });
      this.settings = settings;
      this.onboardingComplete = settings.onboardingComplete;
    } catch (error) {
      this.onboardingComplete = previous;
      this.announce(`Could not save setup state. ${describeApiError(error)}`);
    }
  }

  async previewFirstRun(): Promise<void> {
    const previousOnboarding = this.onboardingComplete;
    const previousSubscribed = this.subscribed;
    const previousLocal = this.localConnected;
    this.onboardingComplete = false;
    this.subscribed = [];
    this.localConnected = [];
    this.activeSource = "all";
    if (isWebBackend()) {
      // Same local-only rule as restoreDemoSources: a preview must not clear
      // or replace the user's real server settings.
      this.announce(
        "First run preview ready. Your saved settings were not changed.",
      );
      return;
    }
    try {
      const settings = await settingsUpdate({
        onboardingComplete: false,
        subscribedProviders: [],
        localServers: [],
      });
      this.settings = settings;
      this.announce("First run preview ready");
    } catch (error) {
      this.onboardingComplete = previousOnboarding;
      this.subscribed = previousSubscribed;
      this.localConnected = previousLocal;
      this.announce(`Could not save setup state. ${describeApiError(error)}`);
    }
  }

  async refreshMediaServers(): Promise<void> {
    try {
      this.mediaServers = await mediaServerList();
      this.jellyfinEpoch += 1;
      this.plexEpoch += 1;
    } catch (error) {
      this.announce(`Could not read media servers. ${describeApiError(error)}`);
    }
  }

  async setJellyfinPreview(state: DemoJellyfinState): Promise<void> {
    setDemoJellyfinState(state);
    this.mediaServers = await mediaServerList();
    this.jellyfinEpoch += 1;
    this.announce(
      state === "setup"
        ? "Jellyfin setup preview ready"
        : state === "empty"
          ? "Empty Jellyfin library preview ready"
          : "Jellyfin sample library ready",
    );
  }

  async setPlexPreview(state: DemoPlexState): Promise<void> {
    setDemoPlexState(state);
    this.mediaServers = await mediaServerList();
    this.plexEpoch += 1;
    this.announce(
      state === "setup"
        ? "Plex setup preview ready"
        : state === "empty"
          ? "Empty Plex library preview ready"
          : "Plex sample library ready",
    );
  }

  applyKeyResult(result: TmdbKeyStatus): void {
    this.tmdbKey = result;
    this.demoOverride = false;
    setDemoCatalogueOverride(false);
    this.demo = result.source === null;
    this.syncLibraryMode();
    this.catalogueEpoch += 1;
    catalogue.reset();
    void catalogue.load(true);
    this.announce(keyResultAnnouncement(result));
  }

  useDemoCatalogue(): void {
    this.demoOverride = true;
    setDemoCatalogueOverride(true);
    this.demo = true;
    this.syncLibraryMode();
    this.catalogueEpoch += 1;
    catalogue.reset();
    void catalogue.load(true);
    this.announce("Using the demo catalogue");
  }

  useLiveCatalogue(): void {
    if (this.tmdbKey.source === null) return;
    this.demoOverride = false;
    setDemoCatalogueOverride(false);
    this.demo = false;
    this.syncLibraryMode();
    this.catalogueEpoch += 1;
    catalogue.reset();
    void catalogue.load(true);
    this.announce("Using live TMDB data");
  }

  matchesSource(title: Title, source: ProviderId | "all" = this.activeSource): boolean {
    if (source === "all") return true;
    return title.providers.includes(source);
  }

  getProgress(titleId: string): PlaybackProgress | undefined {
    return this.progress[titleId];
  }

  setProgress(titleId: string, positionMin: number, totalMin: number): void {
    const previous = this.progress;
    const boundedTotal = Math.max(0, totalMin);
    const boundedPosition = Math.min(boundedTotal, Math.max(0, positionMin));
    this.progress = {
      ...this.progress,
      [titleId]: {
        positionMin: boundedPosition,
        totalMin: boundedTotal,
      },
    };

    if (this.demo) return;
    if (isBuiltinPlayableTitle(titleId)) {
      const durationSec = Math.round(boundedTotal * 60);
      const positionSec = Math.round(boundedPosition * 60);
      savePlaybackProgress({
        titleId,
        positionSec,
        durationSec,
        completed: durationSec > 0 && positionSec / durationSec >= 0.9,
        updatedAt: Math.floor(Date.now() / 1000),
      });
      return;
    }

    void progressSet({
      titleId,
      positionSec: Math.round(boundedPosition * 60),
      durationSec: Math.round(boundedTotal * 60),
    })
      .then((summary) => {
        this.progress = {
          ...this.progress,
          [titleId]: progressToPlayback(summary),
        };
      })
      .catch((error: unknown) => {
        this.progress = previous;
        this.announce(`Could not save progress. ${describeApiError(error)}`);
      });
  }

  markFilmWatched(title: Title): void {
    const total = title.runtimeMin ?? this.getProgress(title.id)?.totalMin ?? 0;
    this.setProgress(title.id, total, total);
    this.announce(`${title.title} marked watched`);
  }

  /** Keep the shelf in sync with the player without another IPC write. */
  recordPlayerProgress(
    titleId: string,
    positionSec: number,
    durationSec: number,
  ): void {
    if (durationSec <= 0) return;
    const bounded = Math.min(durationSec, Math.max(0, positionSec));
    this.progress = {
      ...this.progress,
      [titleId]: {
        positionMin: Math.round(bounded / 60),
        totalMin: Math.round(durationSec / 60),
      },
    };
  }

  isEpisodeWatched(titleId: string, season: number, number: number): boolean {
    return this.watchedEpisodes.includes(episodeKey(titleId, season, number));
  }

  toggleEpisode(episode: Episode): void {
    const key = episodeKey(episode.titleId, episode.season, episode.number);
    const watched = this.watchedEpisodes.includes(key);
    const previous = this.watchedEpisodes;
    if (watched) {
      this.watchedEpisodes = this.watchedEpisodes.filter((value) => value !== key);
    } else {
      this.watchedEpisodes = [...this.watchedEpisodes, key];
    }
    const code = `S${episode.season} E${episode.number}`;
    this.announce(
      watched
        ? `${code} ${episode.title} marked unwatched`
        : `${code} ${episode.title} marked watched`,
    );

    if (this.demo || !episode.id) return;

    const durationSec = (episode.runtimeMin ?? 0) * 60;
    void progressSet({
      titleId: episode.titleId,
      episodeId: episode.id,
      positionSec: watched ? 0 : durationSec,
      durationSec,
      completed: !watched,
    }).catch((error: unknown) => {
      this.watchedEpisodes = previous;
      this.announce(`Could not save episode state. ${describeApiError(error)}`);
    });
  }

  syncEpisodeWatchState(
    titleId: string,
    season: number,
    episodes: Episode[],
  ): void {
    const seasonEpisodes = episodes.filter(
      (episode) => episode.season === season,
    );
    const keys = seasonEpisodes.map((episode) =>
      episodeKey(titleId, episode.season, episode.number),
    );
    const known = new Set(keys);
    const watched = seasonEpisodes
      .filter((episode) => episode.watched)
      .map((episode) => episodeKey(titleId, episode.season, episode.number));
    this.watchedEpisodes = [
      ...this.watchedEpisodes.filter((key) => !known.has(key)),
      ...watched,
    ];
  }

  watchedInSeason(titleId: string, season: number, episodes: Episode[]): number {
    return episodes.filter(
      (episode) =>
        episode.season === season &&
        this.isEpisodeWatched(titleId, episode.season, episode.number),
    ).length;
  }

  markedSeasonWatched(titleId: string, season: number, episodes: Episode[]): boolean {
    const seasonEpisodes = episodes.filter((episode) => episode.season === season);
    return (
      seasonEpisodes.length > 0 &&
      seasonEpisodes.every((episode) =>
        this.isEpisodeWatched(titleId, episode.season, episode.number),
      )
    );
  }

  markSeason(
    titleId: string,
    season: number,
    episodes: Episode[],
    watched: boolean,
  ): void {
    const seasonEpisodes = episodes.filter(
      (episode) => episode.season === season,
    );
    const keys = seasonEpisodes.map((episode) =>
      episodeKey(titleId, episode.season, episode.number),
    );
    const previous = this.watchedEpisodes;
    const others = this.watchedEpisodes.filter((key) => !keys.includes(key));
    this.watchedEpisodes = watched ? [...others, ...keys] : others;
    this.announce(
      watched
        ? `Season ${season} marked watched`
        : `Season ${season} marked unwatched`,
    );

    if (this.demo) return;

    const writes = seasonEpisodes.flatMap((episode) => {
      if (!episode.id) return [];
      const durationSec = (episode.runtimeMin ?? 0) * 60;
      return [
        progressSet({
          titleId,
          episodeId: episode.id,
          positionSec: watched ? durationSec : 0,
          durationSec,
          completed: watched,
        }),
      ];
    });
    if (writes.length === 0) return;

    void Promise.allSettled(writes).then((results) => {
      const failure = results.find((result) => result.status === "rejected");
      if (!failure || failure.status !== "rejected") return;
      this.watchedEpisodes = previous;
      this.announce(
        `Could not save the season. ${describeApiError(failure.reason)}`,
      );
    });
  }

  watchedCount(titleId: string): number {
    return this.watchedEpisodes.filter((key) => key.startsWith(`${titleId}-s`)).length;
  }

  async clearHistory(): Promise<void> {
    const previous = this.history;
    const previousLive = this.historyEntries;
    this.history = [];
    this.historyEntries = [];

    if (this.demo) {
      this.announce("History cleared");
      return;
    }

    try {
      const result = await historyClear();
      this.announce(
        result.cleared === 1
          ? "History cleared, 1 entry removed"
          : `History cleared, ${result.cleared} entries removed`,
      );
    } catch (error) {
      this.history = previous;
      this.historyEntries = previousLive;
      this.announce(`Could not clear history. ${describeApiError(error)}`);
    }
  }

  dismissSidebarPromo(): void {
    this.sidebarPromoDismissed = true;
  }

  resetDemo(): void {
    clearPlaybackProgress();
    this.myList = [...demoProfile.myList];
    this.subscribed = [...demoProfile.subscribed];
    this.localConnected = [...demoProfile.localConnected];
    this.activeSource = "all";
    this.progress = progressFromSeeds();
    this.watchedEpisodes = [...demoProfile.watchedEpisodes];
    this.history = [...demoProfile.history];
    this.region = "US";
    this.sidebarPromoDismissed = false;
    this.announce("Demo data reset");
    if (!this.demo) {
      void this.refreshLibrary(true);
      void this.refreshHistory(true);
    }
  }

  announce(message: string): void {
    this.announcement = message;
  }

  showNotice(notice: AppNotice): void {
    if (this.noticeTimer !== null) {
      window.clearTimeout(this.noticeTimer);
    }
    this.notice = notice;
    this.noticeTimer = window.setTimeout(() => {
      this.notice = null;
      this.noticeTimer = null;
    }, 7000);
  }

  dismissNotice(): void {
    if (this.noticeTimer !== null) {
      window.clearTimeout(this.noticeTimer);
      this.noticeTimer = null;
    }
    this.notice = null;
  }

  private async loadBootstrap(): Promise<void> {
    this.bootstrapState = "loading";
    this.runtimeError = "";
    try {
      const payload = await bootstrap();
      this.applyBootstrap(payload);
      this.bootstrapState = "ready";
    } catch (error) {
      this.runtimeError = describeApiError(error);
      this.bootstrapState = "error";
      this.demo = true;
      // A failed web bootstrap must be visible, not silently replaced by
      // demo data. The demo catalogue stays labelled in the UI, and this
      // notice names the server failure behind it.
      if (isWebBackend()) {
        this.announce(
          `Could not reach the server. Showing the demo catalogue. ${this.runtimeError}`,
        );
      }
    }
  }

  private applyBootstrap(payload: Bootstrap): void {
    this.appVersion = payload.appVersion;
    this.schemaVersion = payload.schemaVersion;
    this.demo = this.demoOverride ? true : payload.demoMode;
    setDemoCatalogueOverride(this.demoOverride);
    this.isOwner = payload.isOwner;
    this.tmdbKey = payload.tmdbKey;
    this.region = payload.region;
    this.language = payload.language;
    this.defaultQuality = payload.settings.defaultQuality;
    this.onboardingComplete = payload.onboardingComplete;
    this.settings = payload.settings;
    this.subscribed = payload.settings.subscribedProviders.filter(isProviderId);
    // Jellyfin and Plex state comes from media_servers, not the older
    // local-server slug list.
    this.localConnected = payload.settings.localServers
      .filter(isProviderId)
      .filter((id) => id !== "jellyfin" && id !== "plex");
    this.mediaServers = payload.mediaServers ?? [];
    this.syncLibraryMode();
  }

  private syncLibraryMode(): void {
    this.libraryEpoch += 1;
    if (this.demo) {
      this.libraryEntries = [];
      this.libraryState = "ready";
      this.libraryError = "";
      this.myList = [...demoProfile.myList];
      return;
    }

    this.myList = [];
    this.libraryEntries = [];
    this.libraryState = "loading";
    this.libraryError = "";
    void this.refreshLibrary(true);
  }

  private async loadLibrary(): Promise<void> {
    const epoch = ++this.libraryEpoch;
    this.libraryState = "loading";
    this.libraryError = "";
    try {
      const entries = await libraryList();
      if (epoch !== this.libraryEpoch || this.demo) return;
      const seen = new Set<string>();
      const mapped: CatalogueLibraryEntry[] = [];
      for (const entry of entries) {
        const mappedEntry = toCatalogueLibraryEntry(entry);
        if (!mappedEntry.title || seen.has(mappedEntry.titleId)) continue;
        seen.add(mappedEntry.titleId);
        mapped.push(mappedEntry);
      }
      this.libraryEntries = mapped;
      this.myList = mapped.map((entry) => entry.titleId);
      this.libraryState = "ready";
    } catch (error) {
      if (epoch !== this.libraryEpoch || this.demo) return;
      this.libraryError = describeApiError(error);
      this.libraryState = "error";
    }
  }

  private async loadHistory(): Promise<void> {
    this.historyState = "loading";
    this.historyError = "";
    try {
      const entries = await historyList();
      this.historyEntries = entries.map(toCatalogueHistoryEntry);
      this.historyState = "ready";
    } catch (error) {
      this.historyError = describeApiError(error);
      this.historyState = "error";
    }
  }

  private persistSources(
    previousSubscribed: ProviderId[],
    previousLocal: ProviderId[],
  ): void {
    const subscribed = [...this.subscribed];
    const local = [...this.localConnected];
    this.sourcesQueue = this.sourcesQueue.then(async () => {
      try {
        const settings = await settingsUpdate({
          subscribedProviders: subscribed,
          localServers: local,
        });
        this.settings = settings;
      } catch (error) {
        this.subscribed = previousSubscribed;
        this.localConnected = previousLocal;
        this.announce(`Could not save sources. ${describeApiError(error)}`);
      }
    });
  }
}

export const app = new AppStore();
