<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { check, Update } from "@tauri-apps/plugin-updater";
  import {
    describeApiError,
    getDemoJellyfinState,
    getDemoPlexState,
    JELLYFIN_QUICK_CONNECT_DISABLED,
    jellyfinQuickConnectCancel,
    jellyfinQuickConnectPoll,
    jellyfinQuickConnectStart,
    mediaServerAdd,
    mediaServerOpen,
    mediaServerRemove,
    mediaServerTest,
    plexOpenLink,
    plexPinComplete,
    plexPinStart,
    tmdbClearKey,
    tmdbSetKey,
    tmdbTestKey,
    updateFeedProbe,
    type DemoJellyfinState,
    type DemoPlexState,
    type DefaultQuality,
    type MediaServerSummary,
    type UpdateFeedProbe,
  } from "../api";
  import { providerById, providers } from "../data/demo";
  import { formatLastSeen, hostFromUrl, isPrivateHostInput } from "../jellyfin";
  import { imageCacheStats, type ImageCacheStats } from "../images";
  import { getAppInfo, hasBackend, isTauri, isWebBackend, type AppInfo } from "../ipc";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import { clearKeyMessage, saveKeyMessage } from "../tmdb-key-copy";
  import {
    UPDATE_FEED_MISSING,
    describeFeedProbe,
    downloadLabel,
    downloadPercent,
    formatReleaseDate,
    initialDownloadProgress,
    missingReleaseFeed,
    releaseNotesExcerpt,
    trackDownload,
    type DownloadProgress,
    type UpdatePhase,
  } from "../updater";
  import AttributionFooter from "./AttributionFooter.svelte";
  import Icon from "./Icon.svelte";
  import ProviderMark from "./ProviderMark.svelte";
  import ThirdPartyLicenses from "./ThirdPartyLicenses.svelte";

  let appInfo = $state<AppInfo | null>(null);
  let cacheStats = $state<ImageCacheStats | null>(null);
  let cacheStatus = $state<"loading" | "ready" | "error" | "preview">(
    hasBackend() ? "loading" : "preview",
  );
  let keyInput = $state("");
  let keyMessage = $state("");
  let keyTone = $state<"info" | "success" | "error">("info");
  let keyBusy = $state<"save" | "test" | "clear" | null>(null);

  let jellyfinUrl = $state("");
  let jellyfinUsername = $state("");
  let jellyfinPassword = $state("");
  let jellyfinGrant = $state(false);
  let jellyfinAddOpen = $state(false);
  let jellyfinBusy = $state<"add" | "test" | "remove" | "quick" | null>(null);
  let jellyfinMessage = $state("");
  let jellyfinTone = $state<"info" | "success" | "error">("info");
  let jellyfinTestId = $state("");
  let jellyfinRemoveId = $state("");
  let jellyfinPreview = $state<DemoJellyfinState>(getDemoJellyfinState());

  let jellyfinMode = $state<"password" | "quick">(hasBackend() ? "quick" : "password");
  let jellyfinQuickState = $state<
    "idle" | "starting" | "waiting" | "approved" | "expired" | "canceled" | "error"
  >("idle");
  let jellyfinQuickCode = $state("");
  let jellyfinApproveUrl = $state("");
  let jellyfinQuickHandle = $state("");
  let jellyfinQuickTimer: number | undefined;
  let jellyfinQuickPolling = false;
  let jellyfinOpening = $state("");

  const QUICK_INSTRUCTION =
    "Waiting for approval. Sign in to Jellyfin the way you normally do, single sign-on included, then choose Quick Connect in the user menu and enter the code.";
  const QUICK_EXPIRED = "The code expired. Start again.";
  const QUICK_CANCELED = "Quick Connect canceled.";

  let plexUrl = $state("");
  let plexToken = $state("");
  let plexGrant = $state(false);
  let plexAddOpen = $state(false);
  let plexBusy = $state<"add" | "test" | "remove" | "pin" | null>(null);
  let plexSignInGrant = $state(false);
  let plexPinCode = $state("");
  let plexMessage = $state("");
  let plexTone = $state<"info" | "success" | "error">("info");
  let plexTestId = $state("");
  let plexRemoveId = $state("");
  let plexPreview = $state<DemoPlexState>(getDemoPlexState());

  const streaming = $derived(providers.filter((provider) => !provider.local));
  const qualityOptions: { value: DefaultQuality; label: string }[] = [
    { value: "auto", label: "Auto" },
    { value: "4k", label: "4K" },
    { value: "1080p", label: "1080p" },
    { value: "720p", label: "720p" },
    { value: "480p", label: "480p" },
  ];
  const desktop = $derived(isTauri());
  const backend = $derived(hasBackend());
  const webServer = $derived(isWebBackend() && hasBackend());
  const live = $derived(!app.demo);
  const jellyfinServers = $derived(
    app.mediaServers.filter((server) => server.kind === "jellyfin"),
  );
  const plexServers = $derived(
    app.mediaServers.filter((server) => server.kind === "plex"),
  );
  const jellyfinPrivate = $derived(isPrivateHostInput(jellyfinUrl));
  const jellyfinHost = $derived(hostFromUrl(jellyfinUrl) || "this address");
  const jellyfinConnected = $derived(
    jellyfinServers.filter((server) => server.tokenPresent).length,
  );
  const plexPrivate = $derived(isPrivateHostInput(plexUrl));
  const plexHost = $derived(hostFromUrl(plexUrl) || "this address");
  const plexConnected = $derived(
    plexServers.filter((server) => server.tokenPresent).length,
  );
  const canConnect = $derived(
    jellyfinUrl.trim().length > 0 &&
      jellyfinUsername.trim().length > 0 &&
      jellyfinPassword.length > 0 &&
      (!jellyfinPrivate || jellyfinGrant),
  );
  const canQuickStart = $derived(
    jellyfinUrl.trim().length > 0 && (!jellyfinPrivate || jellyfinGrant),
  );
  const matchingJellyfinServer = $derived(
    jellyfinServers.find(
      (server) => hostFromUrl(server.baseUrl) === hostFromUrl(jellyfinUrl),
    ),
  );
  const canConnectPlex = $derived(
    plexUrl.trim().length > 0 &&
      plexToken.trim().length > 0 &&
      (!plexPrivate || plexGrant),
  );

  type ReleaseInfo = { version: string; date?: string; body?: string };

  let updatePhase = $state<UpdatePhase>("idle");
  let updateMessage = $state(UPDATE_FEED_MISSING);
  let updateInfo = $state<ReleaseInfo | null>(null);
  let updateSoftError = $state(false);
  let download = $state<DownloadProgress>(initialDownloadProgress());
  let activeUpdate: Update | null = null;
  let updaterDisposed = false;
  let feedProbe = $state<UpdateFeedProbe | null>(null);
  let feedProbeError = $state("");
  let probeBusy = $state(false);

  const currentVersion = $derived(
    app.appVersion || appInfo?.version || __APP_VERSION__,
  );
  const updateBusy = $derived(
    updatePhase === "checking" ||
      updatePhase === "downloading" ||
      updatePhase === "installing",
  );
  const updateTone = $derived(
    updatePhase === "error"
      ? updateSoftError
        ? "warning"
        : "error"
      : updatePhase === "current" || updatePhase === "installed"
        ? "success"
        : "muted",
  );
  const updateStatus = $derived(
    updatePhase === "downloading" ? downloadLabel(download) : updateMessage,
  );
  const updatePercent = $derived(downloadPercent(download));
  const updateNotes = $derived(
    updateInfo ? releaseNotesExcerpt(updateInfo.body) : "",
  );

  onMount(() => {
    void app.initRuntime().then(() => app.refreshMediaServers());
    void getAppInfo()
      .then((info) => {
        appInfo = info;
      })
      .catch(() => {
        appInfo = null;
      });
    if (backend) {
      void imageCacheStats()
        .then((stats) => {
          cacheStats = stats;
          cacheStatus = "ready";
        })
        .catch(() => {
          cacheStatus = "error";
        });
    }
  });

  const cacheUsed = $derived(cacheStats ? formatMegabytes(cacheStats.bytesUsed) : "");
  const cacheLimit = $derived(
    cacheStats ? formatMegabytes(cacheStats.byteLimit) : "512 MB",
  );
  const cachePercent = $derived(
    cacheStats && cacheStats.byteLimit > 0
      ? Math.min(
          100,
          Math.round((cacheStats.bytesUsed / cacheStats.byteLimit) * 100),
        )
      : 0,
  );
  const cacheValue = $derived.by(() => {
    if (cacheStatus === "loading") return "Checking...";
    if (cacheStatus === "preview") return "Desktop only";
    if (cacheStatus === "error" || !cacheStats) return "Unavailable";
    const files =
      cacheStats.entryCount === 1
        ? "1 file"
        : `${cacheStats.entryCount.toLocaleString()} files`;
    return `${files} · ${cacheUsed} of ${cacheLimit}`;
  });

  function formatMegabytes(bytes: number): string {
    const megabytes = bytes / (1024 * 1024);
    if (megabytes > 0 && megabytes < 0.1) return "<0.1 MB";
    return `${megabytes.toFixed(megabytes > 0 && megabytes < 10 ? 1 : 0)} MB`;
  }

  function formatCacheDate(value: number | null): string {
    if (!value) return "not recorded";
    return new Date(value * 1000).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
      year: "numeric",
    });
  }

  function keyKindLabel(kind: string): string {
    if (kind === "api_key") return "v3 API key";
    if (kind === "read_token") return "v4 read token";
    return "none";
  }

  async function saveKey(): Promise<void> {
    const candidate = keyInput.trim();
    if (candidate.length === 0) {
      keyMessage = "Enter a TMDB key first.";
      keyTone = "error";
      return;
    }
    keyBusy = "save";
    keyMessage = "";
    try {
      const result = await tmdbSetKey(candidate);
      keyInput = "";
      app.applyKeyResult(result);
      keyMessage = saveKeyMessage(result);
      keyTone = result.demoMode ? "error" : "success";
    } catch (error) {
      keyMessage = describeApiError(error);
      keyTone = "error";
    } finally {
      keyBusy = null;
    }
  }

  async function testKey(): Promise<void> {
    const candidate = keyInput.trim();
    keyBusy = "test";
    keyMessage = "";
    try {
      const result = await tmdbTestKey(candidate.length > 0 ? candidate : undefined);
      keyMessage = result.ok
        ? `TMDB accepted the ${keyKindLabel(result.keyKind)}.`
        : result.message;
      keyTone = result.ok ? "success" : "error";
    } catch (error) {
      keyMessage = describeApiError(error);
      keyTone = "error";
    } finally {
      keyBusy = null;
    }
  }

  async function clearKey(): Promise<void> {
    keyBusy = "clear";
    keyMessage = "";
    try {
      const result = await tmdbClearKey();
      keyInput = "";
      app.applyKeyResult(result);
      keyMessage = clearKeyMessage(result);
      keyTone = "info";
    } catch (error) {
      keyMessage = describeApiError(error);
      keyTone = "error";
    } finally {
      keyBusy = null;
    }
  }

  function resetDemo(): void {
    app.resetDemo();
    keyMessage = "";
    keyTone = "info";
  }

  function stopQuickPolling(): void {
    if (jellyfinQuickTimer !== undefined) {
      window.clearInterval(jellyfinQuickTimer);
      jellyfinQuickTimer = undefined;
    }
    jellyfinQuickPolling = false;
  }

  function setJellyfinMode(mode: "password" | "quick"): void {
    if (jellyfinMode === mode) return;
    stopQuickPolling();
    if (backend && jellyfinQuickHandle) {
      void jellyfinQuickConnectCancel(jellyfinQuickHandle).catch(() => undefined);
    }
    jellyfinQuickHandle = "";
    jellyfinQuickCode = "";
    jellyfinQuickState = "idle";
    jellyfinMode = mode;
    jellyfinMessage = "";
    jellyfinTone = "info";
  }

  async function startQuickConnect(): Promise<void> {
    if (!backend) return;
    const url = jellyfinUrl.trim();
    if (url.length === 0) {
      jellyfinMessage = "Enter the Jellyfin server address.";
      jellyfinTone = "error";
      return;
    }
    if (jellyfinPrivate && !jellyfinGrant) {
      jellyfinMessage =
        "Grant Marquee permission to contact this private network address before Connect.";
      jellyfinTone = "error";
      return;
    }

    stopQuickPolling();
    jellyfinBusy = "quick";
    jellyfinQuickState = "starting";
    jellyfinQuickCode = "";
    jellyfinQuickHandle = "";
    jellyfinMessage = "";
    try {
      const started = await jellyfinQuickConnectStart({
        baseUrl: url,
        allowPrivateNetwork: jellyfinPrivate ? jellyfinGrant : false,
      });
      jellyfinQuickHandle = started.handle;
      jellyfinQuickCode = started.code;
      jellyfinApproveUrl = started.approveUrl;
      jellyfinQuickState = "waiting";
      jellyfinMessage = QUICK_INSTRUCTION;
      jellyfinTone = "info";
      jellyfinQuickTimer = window.setInterval(() => void pollQuickConnect(), 2000);
    } catch (error) {
      const message = describeApiError(error);
      if (message === JELLYFIN_QUICK_CONNECT_DISABLED) {
        setJellyfinMode("password");
        jellyfinMessage = message;
        return;
      }
      jellyfinQuickState = "error";
      jellyfinMessage = message;
      jellyfinTone = "error";
    } finally {
      jellyfinBusy = null;
    }
  }

  async function pollQuickConnect(): Promise<void> {
    if (
      !backend ||
      jellyfinQuickPolling ||
      jellyfinQuickState !== "waiting" ||
      jellyfinQuickHandle.length === 0
    ) {
      return;
    }
    jellyfinQuickPolling = true;
    const handle = jellyfinQuickHandle;
    try {
      const outcome = await jellyfinQuickConnectPoll(handle);
      if (handle !== jellyfinQuickHandle || jellyfinQuickState !== "waiting") return;
      if (outcome.status === "waiting") return;

      stopQuickPolling();
      jellyfinQuickHandle = "";
      jellyfinQuickCode = "";
      if (outcome.status === "expired") {
        jellyfinQuickState = "expired";
        jellyfinMessage = QUICK_EXPIRED;
        jellyfinTone = "error";
        return;
      }

      jellyfinQuickState = "approved";
      jellyfinAddOpen = false;
      jellyfinGrant = false;
      jellyfinPreview = "connected";
      await app.refreshMediaServers();
      jellyfinMessage = backend
        ? `${outcome.server.name} connected. Marquee can read its libraries.`
        : "";
      jellyfinTone = "success";
    } catch (error) {
      if (handle !== jellyfinQuickHandle || jellyfinQuickState !== "waiting") return;
      stopQuickPolling();
      jellyfinQuickHandle = "";
      jellyfinQuickCode = "";
      jellyfinQuickState = "error";
      jellyfinMessage = describeApiError(error);
      jellyfinTone = "error";
    } finally {
      jellyfinQuickPolling = false;
    }
  }

  async function cancelQuickConnect(): Promise<void> {
    const handle = jellyfinQuickHandle;
    stopQuickPolling();
    jellyfinQuickHandle = "";
    jellyfinQuickCode = "";
    jellyfinQuickState = "canceled";
    jellyfinMessage = QUICK_CANCELED;
    jellyfinTone = "info";
    if (!backend || handle.length === 0) return;
    void jellyfinQuickConnectCancel(handle).catch(() => undefined);
  }

  async function openJellyfinServer(server: MediaServerSummary): Promise<void> {
    if (jellyfinOpening.length > 0) return;
    jellyfinOpening = server.id;
    try {
      const opened = await mediaServerOpen(server.id);
      if (jellyfinQuickState !== "waiting") {
        jellyfinMessage = `Opened ${opened.displayHost} in your browser.`;
        jellyfinTone = "info";
      }
    } catch (error) {
      jellyfinMessage = describeApiError(error);
      jellyfinTone = "error";
    } finally {
      jellyfinOpening = "";
    }
  }

  async function openSavedJellyfin(): Promise<void> {
    const server = matchingJellyfinServer;
    if (!server) {
      jellyfinMessage =
        "Marquee opens a saved Jellyfin server. Connect this address once, then try again.";
      jellyfinTone = "info";
      return;
    }
    await openJellyfinServer(server);
  }

  async function connectJellyfin(): Promise<void> {
    const url = jellyfinUrl.trim();
    if (url.length === 0) {
      jellyfinMessage = "Enter the Jellyfin server address.";
      jellyfinTone = "error";
      return;
    }
    if (jellyfinUsername.trim().length === 0 || jellyfinPassword.length === 0) {
      jellyfinMessage = "Enter the Jellyfin username and password.";
      jellyfinTone = "error";
      return;
    }
    if (jellyfinPrivate && !jellyfinGrant) {
      jellyfinMessage =
        "Grant Marquee permission to contact this private network address before Connect.";
      jellyfinTone = "error";
      return;
    }

    jellyfinBusy = "add";
    jellyfinMessage = "";
    try {
      const server = await mediaServerAdd({
        kind: "jellyfin",
        baseUrl: url,
        username: jellyfinUsername.trim(),
        password: jellyfinPassword,
        allowPrivateNetwork: jellyfinPrivate ? jellyfinGrant : false,
      });
      jellyfinPassword = "";
      jellyfinGrant = false;
      jellyfinAddOpen = false;
      jellyfinPreview = "connected";
      await app.refreshMediaServers();
      jellyfinMessage = backend
        ? `${server.name} connected. Marquee can read its libraries.`
        : "Sample Jellyfin library connected in the preview. No server was contacted.";
      jellyfinTone = "success";
    } catch (error) {
      jellyfinMessage = describeApiError(error);
      jellyfinTone = "error";
    } finally {
      jellyfinBusy = null;
    }
  }

  async function testJellyfin(server: MediaServerSummary): Promise<void> {
    jellyfinBusy = "test";
    jellyfinTestId = server.id;
    jellyfinRemoveId = "";
    jellyfinMessage = "";
    try {
      const health = await mediaServerTest(server.id);
      await app.refreshMediaServers();
      jellyfinMessage = backend
        ? `${health.serverName} answered as ${health.userName}. Jellyfin ${health.version || "version unknown"}.`
        : health.message;
      jellyfinTone = "success";
    } catch (error) {
      jellyfinMessage = describeApiError(error);
      jellyfinTone = "error";
    } finally {
      jellyfinBusy = null;
      jellyfinTestId = "";
    }
  }

  async function removeJellyfin(server: MediaServerSummary): Promise<void> {
    if (jellyfinRemoveId !== server.id) {
      jellyfinRemoveId = server.id;
      jellyfinMessage = `Remove ${server.name}? Click Confirm remove to delete the saved connection.`;
      jellyfinTone = "info";
      return;
    }
    jellyfinBusy = "remove";
    jellyfinMessage = "";
    try {
      await mediaServerRemove(server.id);
      jellyfinRemoveId = "";
      await app.refreshMediaServers();
      jellyfinPreview = app.jellyfinConnected ? "connected" : "setup";
      jellyfinMessage = "Jellyfin server removed. Its access token was deleted.";
      jellyfinTone = "info";
    } catch (error) {
      jellyfinMessage = describeApiError(error);
      jellyfinTone = "error";
    } finally {
      jellyfinBusy = null;
    }
  }

  async function previewJellyfin(state: DemoJellyfinState): Promise<void> {
    jellyfinPreview = state;
    await app.setJellyfinPreview(state);
    jellyfinMessage =
      state === "setup"
        ? "Setup preview. Add a server in the form above."
        : state === "empty"
          ? "Empty library preview. The server answers with no films or series."
          : "Sample library preview is back.";
    jellyfinTone = "info";
  }

  async function startPlexSignIn(): Promise<void> {
    if (!backend || plexBusy !== null) return;
    plexBusy = "pin";
    plexPinCode = "";
    plexMessage = "";
    plexTone = "info";
    try {
      const pin = await plexPinStart();
      plexPinCode = pin.code;
      void plexOpenLink().catch(() => {
        // The code is still shown; the user can open plex.tv/link manually.
      });
      const server = await plexPinComplete(pin.id, plexSignInGrant);
      plexPinCode = "";
      plexSignInGrant = false;
      plexPreview = "connected";
      await app.refreshMediaServers();
      plexMessage = `${server.name} connected through Plex sign-in.`;
      plexTone = "success";
    } catch (error) {
      plexPinCode = "";
      plexMessage = describeApiError(error);
      plexTone = "error";
    } finally {
      plexBusy = null;
    }
  }

  async function connectPlex(): Promise<void> {
    const url = plexUrl.trim();
    const token = plexToken.trim();
    if (url.length === 0) {
      plexMessage = "Enter the Plex server address.";
      plexTone = "error";
      return;
    }
    if (token.length === 0) {
      plexMessage = "Enter the Plex token.";
      plexTone = "error";
      return;
    }
    if (plexPrivate && !plexGrant) {
      plexMessage =
        "Grant Marquee permission to contact this private network address before Connect.";
      plexTone = "error";
      return;
    }

    plexBusy = "add";
    plexMessage = "";
    try {
      const server = await mediaServerAdd({
        kind: "plex",
        baseUrl: url,
        token,
        allowPrivateNetwork: plexPrivate ? plexGrant : false,
      });
      plexToken = "";
      plexGrant = false;
      plexAddOpen = false;
      plexPreview = "connected";
      await app.refreshMediaServers();
      plexMessage = backend
        ? `${server.name} connected. Marquee can read its movie and show libraries.`
        : "Sample Plex library connected in the preview. No server was contacted.";
      plexTone = "success";
    } catch (error) {
      plexMessage = describeApiError(error);
      plexTone = "error";
    } finally {
      plexBusy = null;
    }
  }

  async function testPlex(server: MediaServerSummary): Promise<void> {
    plexBusy = "test";
    plexTestId = server.id;
    plexRemoveId = "";
    plexMessage = "";
    try {
      const health = await mediaServerTest(server.id);
      await app.refreshMediaServers();
      plexMessage = backend
        ? `${health.serverName} answered. Plex ${health.version || "version unknown"}. ${
            health.movieLibraries ?? 0
          } movie libraries and ${health.showLibraries ?? 0} show libraries.`
        : health.message;
      plexTone = "success";
    } catch (error) {
      plexMessage = describeApiError(error);
      plexTone = "error";
    } finally {
      plexBusy = null;
      plexTestId = "";
    }
  }

  async function removePlex(server: MediaServerSummary): Promise<void> {
    if (plexRemoveId !== server.id) {
      plexRemoveId = server.id;
      plexMessage = `Remove ${server.name}? Click Confirm remove to delete the saved connection.`;
      plexTone = "info";
      return;
    }
    plexBusy = "remove";
    plexMessage = "";
    try {
      await mediaServerRemove(server.id);
      plexRemoveId = "";
      await app.refreshMediaServers();
      plexPreview = app.plexConnected ? "connected" : "setup";
      plexMessage = backend
        ? "Plex server removed. Its token was deleted."
        : "Sample Plex server removed from the preview. No server or token was touched.";
      plexTone = "info";
    } catch (error) {
      plexMessage = describeApiError(error);
      plexTone = "error";
    } finally {
      plexBusy = null;
    }
  }

  async function previewPlex(state: DemoPlexState): Promise<void> {
    plexPreview = state;
    await app.setPlexPreview(state);
    plexMessage =
      state === "setup"
        ? "Setup preview. Add a Plex server in the form above."
        : state === "empty"
          ? "Empty library preview. The server answers with no films or series."
          : "Sample Plex library preview is back.";
    plexTone = "info";
  }

  async function previewFirstRun(): Promise<void> {
    await app.previewFirstRun();
    router.navigate("/home");
  }

  async function closeActiveUpdate(): Promise<void> {
    const previous = activeUpdate;
    activeUpdate = null;
    if (!previous) return;
    try {
      await previous.close();
    } catch {
      // The plugin releases the resource when the app closes.
    }
  }

  async function runFeedProbe(): Promise<void> {
    if (!backend || probeBusy) return;
    probeBusy = true;
    feedProbe = null;
    feedProbeError = "";
    try {
      feedProbe = await updateFeedProbe();
    } catch (error) {
      feedProbeError = describeApiError(error);
    } finally {
      probeBusy = false;
    }
  }

  async function checkForUpdates(): Promise<void> {
    if (!desktop || updateBusy) return;
    updatePhase = "checking";
    updateMessage = "Checking the signed release feed.";
    updateInfo = null;
    updateSoftError = false;
    feedProbe = null;
    feedProbeError = "";
    download = initialDownloadProgress();
    await closeActiveUpdate();
    const retryDelays = [1000, 2000, 3000];
    let found: Update | null = null;
    let lastError: unknown = null;
    let attempt = 0;
    let probeRequest: Promise<UpdateFeedProbe> | null = null;
    while (true) {
      try {
        found = await check();
        lastError = null;
        break;
      } catch (error) {
        lastError = error;
        const delay = retryDelays[attempt];
        if (delay === undefined || !missingReleaseFeed(error)) break;
        if (!probeRequest) {
          // One probe in parallel with the retries. It is shown only when the
          // final result is the soft error, so a recovered check stays clean.
          probeBusy = true;
          probeRequest = updateFeedProbe().finally(() => {
            probeBusy = false;
          });
          void probeRequest.catch(() => {});
        }
        attempt += 1;
        // A first read right after an installer restart can miss the release
        // redirect while the connection warms up. Retry a few times before
        // showing the soft error.
        await new Promise<void>((resolve) => {
          window.setTimeout(resolve, delay);
        });
        if (updaterDisposed) return;
      }
    }
    if (updaterDisposed) {
      if (found) await found.close().catch(() => {});
      return;
    }
    if (lastError) {
      const absent = missingReleaseFeed(lastError);
      updatePhase = "error";
      updateSoftError = absent;
      updateMessage = absent
        ? UPDATE_FEED_MISSING
        : `Update check failed. ${describeApiError(lastError)}`;
      if (absent && probeRequest) {
        try {
          feedProbe = await probeRequest;
        } catch (error) {
          feedProbeError = describeApiError(error);
        }
      }
      return;
    }
    if (!found) {
      updatePhase = "current";
      updateMessage = "You are up to date.";
      return;
    }
    activeUpdate = found;
    updateInfo = { version: found.version, date: found.date, body: found.body };
    updatePhase = "available";
    updateMessage = `Marquee ${found.version} is available.`;
  }

  async function downloadUpdate(): Promise<void> {
    const update = activeUpdate;
    if (!update || updateBusy) return;
    const version = updateInfo?.version ?? update.version;
    updateSoftError = false;
    updatePhase = "downloading";
    updateMessage = `Downloading Marquee ${version}.`;
    download = initialDownloadProgress();
    try {
      await update.download((event) => {
        download = trackDownload(download, event);
      });
      if (updaterDisposed) return;
      updatePhase = "ready";
      updateMessage = `Marquee ${version} is downloaded. Install it to finish.`;
    } catch (error) {
      if (updaterDisposed) return;
      updatePhase = "error";
      updateSoftError = false;
      updateMessage = `Update download failed. ${describeApiError(error)}`;
    }
  }

  async function installUpdate(): Promise<void> {
    const update = activeUpdate;
    if (!update || updateBusy) return;
    const version = updateInfo?.version ?? update.version;
    updateSoftError = false;
    updatePhase = "installing";
    updateMessage = `Installing Marquee ${version}. Marquee closes and reopens when the installer finishes.`;
    try {
      await update.install({ restartAfterInstall: true });
      if (updaterDisposed) return;
      updatePhase = "installed";
      updateMessage = `Marquee ${version} is installed. Marquee reopens when the installer finishes.`;
    } catch (error) {
      if (updaterDisposed) return;
      updatePhase = "error";
      updateSoftError = false;
      updateMessage = `Update install failed. ${describeApiError(error)}`;
    }
  }

  onDestroy(() => {
    stopQuickPolling();
    if (backend && jellyfinQuickHandle) {
      void jellyfinQuickConnectCancel(jellyfinQuickHandle).catch(() => undefined);
    }
    updaterDisposed = true;
    void closeActiveUpdate();
  });
</script>

<div class="page">
  <header class="settings-head">
    <div>
      <div class="eyebrow-row">
        <p class="eyebrow">App</p>
        <span class="demo-chip" class:live>
          <Icon name="info" size={13} />
          {app.demo ? "Demo catalogue" : "Live data"}
        </span>
      </div>
      <h1 class="page-title">Settings</h1>
      <p class="subtitle">
        Sources, region, metadata and the shape of this build.
      </p>
    </div>
  </header>

  <div class="settings-layout">
    <div class="settings-main">
      <section class="panel" aria-labelledby="appearance-title">
        <div class="panel-head">
          <div>
            <h2 id="appearance-title">Appearance</h2>
            <p>Ember dark is the signature theme for v1.</p>
          </div>
        </div>
        <div class="theme-row">
          <div class="theme-card active">
            <span class="theme-swatch dark" aria-hidden="true"></span>
            <span class="theme-copy">
              <b>Ember dark</b>
              <span>Warm near-black, paper text, amber signal.</span>
            </span>
            <span class="selected"><Icon name="check" size={14} /> On</span>
          </div>
          <button class="theme-card" disabled title="Ships after the Ember system settles">
            <span class="theme-swatch light" aria-hidden="true"></span>
            <span class="theme-copy">
              <b>Light</b>
              <span>Not in v1.</span>
            </span>
          </button>
          <button class="theme-card" disabled title="Ships after the Ember system settles">
            <span class="theme-swatch system" aria-hidden="true"></span>
            <span class="theme-copy">
              <b>System</b>
              <span>Not in v1.</span>
            </span>
          </button>
        </div>
        <p class="panel-note">
          Light and system themes arrive after the Ember token and contrast
          system is proven. Dark is the signature theme for now.
        </p>
      </section>

      <section class="panel" aria-labelledby="playback-title">
        <div class="panel-head">
          <div>
            <h2 id="playback-title">Playback</h2>
            <p>The quality the player starts with.</p>
          </div>
        </div>
        <label class="field">
          <span class="field-icon"><Icon name="play" size={17} /></span>
          <span class="field-label">Default quality</span>
          <select
            value={app.defaultQuality}
            onchange={(event) => {
              const target = event.currentTarget;
              if (target instanceof HTMLSelectElement) {
                void app.setDefaultQuality(target.value as DefaultQuality);
              }
            }}
          >
            {#each qualityOptions as option (option.value)}
              <option value={option.value}>{option.label}</option>
            {/each}
          </select>
        </label>
        <p class="panel-note">
          Auto picks the best direct stream up to 1080p. The player always lists
          every direct stream it can play, starting with the saved choice.
        </p>
      </section>

      <section class="panel" aria-labelledby="region-title">
        <div class="panel-head">
          <div>
            <h2 id="region-title">Region</h2>
            <p>Where availability is checked for offers and Home.</p>
          </div>
        </div>
        <label class="field">
          <span class="field-icon"><Icon name="globe" size={17} /></span>
          <span class="field-label">Availability region</span>
          <select
            value={app.region}
            onchange={(event) => {
              const target = event.currentTarget;
              if (target instanceof HTMLSelectElement) {
                void app.setRegion(target.value);
              }
            }}
          >
            <option value="US">United States</option>
            <option value="GB">United Kingdom</option>
            <option value="CA">Canada</option>
            <option value="AU">Australia</option>
            <option value="DE">Germany</option>
          </select>
        </label>
        <p class="panel-note">
          {desktop
            ? "Region is saved on this device. Home refreshes the catalogue after a change."
            : webServer
              ? "Region is saved per user on the server. Home refreshes the catalogue after a change."
              : "In this preview the region is not saved. Home refreshes the catalogue after a change."}
        </p>
      </section>

      <section class="panel" aria-labelledby="sources-title">
        <div class="panel-head">
          <div>
            <h2 id="sources-title">Sources</h2>
            <p>Declare subscriptions, or connect a local server.</p>
          </div>
          <span class="state-summary num">
            {app.subscribedCount} subscribed · {jellyfinConnected} Jellyfin · {plexConnected} Plex
          </span>
        </div>

        <div class="source-group">
          <h3>Streaming</h3>
          {#each streaming as provider (provider.id)}
            {@const active = app.sourceState(provider.id) === "subscribed"}
            <div class="source-row">
              <span class="source-logo">
                <ProviderMark provider={provider} height={18} />
              </span>
              <span class="source-state" class:on={active}>{active ? "SUB" : "OFF"}</span>
              <button
                class="switch"
                role="switch"
                aria-checked={active}
                aria-label={`${active ? "Remove" : "Add"} ${provider.name} subscription`}
                onclick={() => app.toggleSubscribed(provider.id)}
              >
                <span class="switch-thumb"></span>
              </button>
            </div>
          {/each}
        </div>

        <div class="source-group local-group">
          <h3>Local servers</h3>
          <p class="panel-note">
            {desktop
              ? "Jellyfin and Plex each have their own connection panel below. Their state comes from Windows Credential Manager and the saved server rows, not from this list."
              : webServer
                ? "Jellyfin and Plex each have their own connection panel below. Their state comes from the server-side encrypted secret store and the saved server rows, not from this list."
                : "Jellyfin and Plex each have their own connection panel below. Their state comes from the saved server rows, not from this list."}
          </p>
        </div>
      </section>

      <section class="panel" aria-labelledby="jellyfin-title">
        <div class="panel-head">
          <div>
            <h2 id="jellyfin-title">Jellyfin</h2>
            <p>A server on your network, read by Marquee directly.</p>
          </div>
          <span class="key-status">
            {jellyfinConnected > 0
              ? `${jellyfinConnected} connected`
              : "Setup needed"}
          </span>
        </div>

        {#each jellyfinServers as server (server.id)}
          <div class="server-card">
            <div class="server-main">
              <span class="server-logo">
                <ProviderMark
                  provider={providerById("jellyfin")}
                  height={18}
                  showLocalName={false}
                />
              </span>
              <span class="server-copy">
                <b>{server.name}</b>
                <span>{server.baseUrl}{#if server.userName} · {server.userName}{/if}</span>
                <span>
                  Jellyfin {server.version ?? "version unknown"} · Last seen
                  {formatLastSeen(server.lastSeenAt)}
                </span>
              </span>
              <span class="server-state" class:on={server.tokenPresent}>
                {server.tokenPresent ? "CONNECTED" : "SETUP NEEDED"}
              </span>
            </div>
            <div class="server-actions">
              <button
                class="text-button"
                onclick={() => void openJellyfinServer(server)}
                disabled={jellyfinOpening === server.id}
              >
                {jellyfinOpening === server.id ? "Opening..." : "Open in browser"}
              </button>
              <button
                class="text-button"
                onclick={() => void testJellyfin(server)}
                disabled={jellyfinBusy !== null || !server.tokenPresent}
              >
                {jellyfinBusy === "test" && jellyfinTestId === server.id
                  ? "Testing..."
                  : "Test"}
              </button>
              <button
                class="text-button danger"
                onclick={() => void removeJellyfin(server)}
                disabled={jellyfinBusy !== null}
              >
                {jellyfinRemoveId === server.id ? "Confirm remove" : "Remove"}
              </button>
            </div>
          </div>
        {/each}

        {#if jellyfinServers.length === 0 || jellyfinAddOpen}
          <div class="server-form">
            <label class="field" for="jellyfin-url">
              <span class="field-icon"><Icon name="server" size={17} /></span>
              <span class="field-label">Server URL</span>
              <input
                id="jellyfin-url"
                type="text"
                inputmode="url"
                placeholder="http://127.0.0.1:8096"
                autocomplete="off"
                spellcheck="false"
                bind:value={jellyfinUrl}
                oninput={() => {
                  jellyfinGrant = false;
                }}
                disabled={jellyfinBusy !== null}
              />
            </label>
            <label class="grant-check">
              <input
                type="checkbox"
                checked={jellyfinMode === "password"}
                onchange={() =>
                  setJellyfinMode(jellyfinMode === "quick" ? "password" : "quick")}
              />
              <span>Use a username and password instead</span>
            </label>

            {#if jellyfinMode === "quick"}
              <div class="private-grant">
                {#if !backend}
                  <p class="pin-wait">
                    Preview only. Quick Connect signs in through the desktop app. No
                    command is called here.
                  </p>
                {:else if jellyfinQuickState === "starting"}
                  <p class="pin-wait">Starting Quick Connect...</p>
                {:else if jellyfinQuickState === "waiting"}
                  <p><b>Enter this code in Jellyfin: {jellyfinQuickCode}</b></p>
                  <div class="pin-actions">
                    <a
                      class="button-line"
                      href={jellyfinApproveUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                    >
                      Open Jellyfin to approve
                    </a>
                    <span class="pin-wait">Server: {jellyfinUrl.trim()}</span>
                  </div>
                {/if}
              </div>
            {:else}
              <label class="field" for="jellyfin-user">
                <span class="field-icon"><Icon name="globe" size={17} /></span>
                <span class="field-label">Username</span>
                <input
                  id="jellyfin-user"
                  type="text"
                  autocomplete="username"
                  spellcheck="false"
                  bind:value={jellyfinUsername}
                  disabled={jellyfinBusy !== null}
                />
              </label>
              <label class="field" for="jellyfin-password">
                <span class="field-icon"><Icon name="key" size={17} /></span>
                <span class="field-label">Password</span>
                <input
                  id="jellyfin-password"
                  type="password"
                  autocomplete="new-password"
                  bind:value={jellyfinPassword}
                  disabled={jellyfinBusy !== null}
                />
              </label>
            {/if}

            {#if jellyfinPrivate}
              <div class="private-grant">
                <p>
                  <b>{jellyfinHost}</b> is a private network address. Marquee
                  will not contact it until you grant permission. The person who
                  hosts this server must also have allowed it.
                </p>
                <label class="grant-check">
                  <input type="checkbox" bind:checked={jellyfinGrant} />
                  <span>
                    Allow Marquee to connect to this private network address.
                    This grant covers only {jellyfinHost}.
                  </span>
                </label>
                {#if jellyfinUrl.trim().toLowerCase().startsWith("http://")}
                  <p class="http-warning">
                    This address uses plain HTTP. The password and token are not
                    encrypted on the network. Use HTTPS if the server supports
                    it.
                  </p>
                {/if}
              </div>
            {/if}

            <div class="key-actions">
              {#if jellyfinMode === "password"}
                <button
                  class="button-line"
                  onclick={() => void connectJellyfin()}
                  disabled={!canConnect || jellyfinBusy !== null}
                >
                  {jellyfinBusy === "add" ? "Connecting..." : "Connect"}
                </button>
                {#if jellyfinServers.length > 0}
                  <button
                    class="text-button"
                    onclick={() => {
                      jellyfinAddOpen = false;
                      jellyfinPassword = "";
                      jellyfinGrant = false;
                    }}
                    disabled={jellyfinBusy !== null}
                  >
                    Cancel
                  </button>
                {/if}
              {:else if backend}
                <button
                  class="button-line"
                  onclick={() => void startQuickConnect()}
                  disabled={!canQuickStart || jellyfinBusy !== null}
                >
                  {jellyfinQuickState === "starting"
                    ? "Starting..."
                    : jellyfinQuickState === "idle" ||
                        jellyfinQuickState === "approved"
                      ? "Connect"
                      : "Start again"}
                </button>
                {#if jellyfinQuickState === "waiting"}
                  <button class="text-button" onclick={() => void cancelQuickConnect()}>
                    Cancel
                  </button>
                {/if}
                {#if jellyfinServers.length > 0}
                  <button
                    class="text-button"
                    onclick={() => {
                      stopQuickPolling();
                      jellyfinQuickHandle = "";
                      jellyfinQuickCode = "";
                      jellyfinQuickState = "idle";
                      jellyfinAddOpen = false;
                      jellyfinGrant = false;
                    }}
                    disabled={jellyfinBusy !== null}
                  >
                    Close
                  </button>
                {/if}
              {/if}
              <button
                type="button"
                class="text-button"
                onclick={() => void openSavedJellyfin()}
                disabled={jellyfinOpening.length > 0}
              >
                {jellyfinOpening.length > 0 ? "Opening..." : "Open in browser"}
              </button>
            </div>
          </div>
        {:else}
          <button
            class="button-line"
            onclick={() => {
              stopQuickPolling();
              jellyfinQuickHandle = "";
              jellyfinQuickCode = "";
              jellyfinQuickState = "idle";
              jellyfinAddOpen = true;
            }}
          >
            <Icon name="plus" size={15} />
            Add another server
          </button>
        {/if}

        {#if jellyfinMessage}
          <p
            class="key-message"
            class:error={jellyfinTone === "error"}
            class:success={jellyfinTone === "success"}
            role="status"
          >
            {jellyfinMessage}
          </p>
        {/if}

        {#if !backend}
          <div class="preview-switch">
            <span>Preview state</span>
            <button
              class:active={jellyfinPreview === "connected"}
              onclick={() => void previewJellyfin("connected")}
            >
              Connected library
            </button>
            <button
              class:active={jellyfinPreview === "empty"}
              onclick={() => void previewJellyfin("empty")}
            >
              Empty library
            </button>
            <button
              class:active={jellyfinPreview === "setup"}
              onclick={() => void previewJellyfin("setup")}
            >
              Setup needed
            </button>
          </div>
        {/if}

        <p class="panel-note">
          {backend
            ? "Marquee talks to the server directly. The access token is stored by Marquee, sent only in a request header and never written to the database or a URL. Playback, images and progress go through Marquee with a separate session token."
            : "This browser preview uses a sample Jellyfin library and a labelled sample clip for playback. The desktop app contacts the real server and keeps the access token in Windows Credential Manager."}
        </p>
      </section>

      <section class="panel" aria-labelledby="plex-title">
        <div class="panel-head">
          <div>
            <h2 id="plex-title">Plex</h2>
            <p>A server on your network, read with a Plex token.</p>
          </div>
          <span class="key-status">
            {plexConnected > 0
              ? `${plexConnected} connected`
              : "Setup needed"}
          </span>
        </div>

        {#each plexServers as server (server.id)}
          <div class="server-card">
            <div class="server-main">
              <span class="server-logo">
                <ProviderMark
                  provider={providerById("plex")}
                  height={18}
                  showLocalName={false}
                />
              </span>
              <span class="server-copy">
                <b>{server.name}</b>
                <span>{server.baseUrl}</span>
                <span>
                  Plex {server.version ?? "version unknown"} · Last seen
                  {formatLastSeen(server.lastSeenAt)}
                </span>
                {#if server.movieLibraries !== null || server.showLibraries !== null}
                  <span>
                    {server.movieLibraries ?? 0} movie libraries · {server.showLibraries ?? 0} show libraries
                  </span>
                {/if}
              </span>
              <span class="server-state" class:on={server.tokenPresent}>
                {server.tokenPresent ? "CONNECTED" : "SETUP NEEDED"}
              </span>
            </div>
            <div class="server-actions">
              <button
                class="text-button"
                onclick={() => void testPlex(server)}
                disabled={plexBusy !== null || !server.tokenPresent}
              >
                {plexBusy === "test" && plexTestId === server.id
                  ? "Testing..."
                  : "Test"}
              </button>
              <button
                class="text-button danger"
                onclick={() => void removePlex(server)}
                disabled={plexBusy !== null}
              >
                {plexRemoveId === server.id ? "Confirm remove" : "Remove"}
              </button>
            </div>
          </div>
        {/each}

        {#if backend}
          <div class="pin-block">
            <div class="pin-head">
              <div>
                <b>Sign in with Plex</b>
                <span>Use a short code at plex.tv/link. No token copy needed.</span>
              </div>
              {#if plexBusy === "pin"}
                <span class="key-status">WAITING</span>
              {/if}
            </div>
            {#if plexPinCode}
              <p class="pin-code">
                Enter <b class="pin-code-value">{plexPinCode}</b> at
                <b>plex.tv/link</b>. The code expires in about 15 minutes.
              </p>
              <div class="pin-actions">
                <button
                  type="button"
                  class="button-line"
                  onclick={() => void plexOpenLink()}
                >
                  Open plex.tv/link
                </button>
                <span class="pin-wait">Waiting for Plex...</span>
              </div>
            {:else if plexBusy === "pin"}
              <p class="pin-code">Starting the Plex sign-in...</p>
            {:else}
              <p class="pin-help">
                Sign in with your Plex account and Marquee adds your server. The
                sign-in token stays in Rust and never reaches the page.
              </p>
              <label class="grant-check">
                <input
                  type="checkbox"
                  bind:checked={plexSignInGrant}
                  disabled={plexBusy !== null}
                />
                <span>
                  Allow Marquee to connect to a private network address. This
                  covers a local Plex connection; a public HTTPS connection does
                  not need it.
                </span>
              </label>
              <div class="pin-actions">
                <button
                  class="button-line"
                  onclick={() => void startPlexSignIn()}
                  disabled={plexBusy !== null}
                >
                  Sign in with Plex
                </button>
              </div>
            {/if}
          </div>
        {/if}

        {#if plexServers.length === 0 || plexAddOpen}
          <div class="server-form">
            <label class="field" for="plex-url">
              <span class="field-icon"><Icon name="server" size={17} /></span>
              <span class="field-label">Server URL</span>
              <input
                id="plex-url"
                type="text"
                inputmode="url"
                placeholder="http://127.0.0.1:32400"
                autocomplete="off"
                spellcheck="false"
                bind:value={plexUrl}
                oninput={() => {
                  plexGrant = false;
                }}
                disabled={plexBusy !== null}
              />
            </label>
            <label class="field" for="plex-token">
              <span class="field-icon"><Icon name="key" size={17} /></span>
              <span class="field-label">Plex token</span>
              <input
                id="plex-token"
                type="password"
                autocomplete="off"
                spellcheck="false"
                bind:value={plexToken}
                disabled={plexBusy !== null}
              />
            </label>
            <p class="token-help">
              In the Plex web app, open a library item, choose Get Info, then View
              XML. Copy the X-Plex-Token value from the address bar. The token is
              cleared after Connect. Plex PIN sign-in is not built yet, so paste a
              token for now.
            </p>

            {#if plexPrivate}
              <div class="private-grant">
                <p>
                  <b>{plexHost}</b> is a private network address. Marquee will not
                  contact it until you grant permission. The person who hosts
                  this server must also have allowed it.
                </p>
                <label class="grant-check">
                  <input type="checkbox" bind:checked={plexGrant} />
                  <span>
                    Allow Marquee to connect to this private network address.
                    This grant covers only {plexHost}.
                  </span>
                </label>
                {#if plexUrl.trim().toLowerCase().startsWith("http://")}
                  <p class="http-warning">
                    This address uses plain HTTP. The token and artwork are not
                    encrypted on the network. Use HTTPS if the server supports
                    it.
                  </p>
                {/if}
              </div>
            {/if}

            <div class="key-actions">
              <button
                class="button-line"
                onclick={() => void connectPlex()}
                disabled={!canConnectPlex || plexBusy !== null}
              >
                {plexBusy === "add" ? "Connecting..." : "Connect"}
              </button>
              {#if plexServers.length > 0}
                <button
                  class="text-button"
                  onclick={() => {
                    plexAddOpen = false;
                    plexToken = "";
                    plexGrant = false;
                  }}
                  disabled={plexBusy !== null}
                >
                  Cancel
                </button>
              {/if}
            </div>
          </div>
        {:else}
          <button class="button-line" onclick={() => (plexAddOpen = true)}>
            <Icon name="plus" size={15} />
            Add another server
          </button>
        {/if}

        {#if plexMessage}
          <p
            class="key-message"
            class:error={plexTone === "error"}
            class:success={plexTone === "success"}
            role="status"
          >
            {plexMessage}
          </p>
        {/if}

        {#if !backend}
          <div class="preview-switch">
            <span>Preview state</span>
            <button
              class:active={plexPreview === "connected"}
              onclick={() => void previewPlex("connected")}
            >
              Connected library
            </button>
            <button
              class:active={plexPreview === "empty"}
              onclick={() => void previewPlex("empty")}
            >
              Empty library
            </button>
            <button
              class:active={plexPreview === "setup"}
              onclick={() => void previewPlex("setup")}
            >
              Setup needed
            </button>
          </div>
        {/if}

        <p class="panel-note">
          {backend
            ? "Marquee reads Plex libraries with the token in the X-Plex-Token header. The token is stored by Marquee and never written to the database, a URL or a log line. Posters, stills and direct play go through Marquee, with progress sent to the Plex timeline."
            : "This browser preview uses a sample Plex library and never contacts a server. The desktop app stores the token in Windows Credential Manager and reads the real server."}
        </p>
      </section>

      <section class="panel" aria-labelledby="metadata-title">
        <div class="panel-head">
          <div>
            <h2 id="metadata-title">Metadata</h2>
            <p>TMDB supplies artwork, scores and availability.</p>
          </div>
          <span class="key-status">
            {app.keyPresent
              ? `Key present · ${keyKindLabel(app.keyKind)}`
              : "No key stored"}
          </span>
        </div>
        <label class="field key-field" for="tmdb-key">
          <span class="field-icon"><Icon name="key" size={17} /></span>
          <span class="field-label">TMDB API key</span>
          <input
            id="tmdb-key"
            type="password"
            placeholder={app.keyPresent ? "Enter a new key to replace it" : "Paste your TMDB API key"}
            autocomplete="off"
            spellcheck="false"
            bind:value={keyInput}
            disabled={keyBusy !== null}
          />
        </label>
        <div class="key-actions">
          <button
            class="button-line"
            onclick={() => void saveKey()}
            disabled={keyBusy !== null}
          >
            {keyBusy === "save" ? "Saving..." : "Save key"}
          </button>
          <button
            class="text-button"
            onclick={() => void testKey()}
            disabled={keyBusy !== null}
          >
            {keyBusy === "test" ? "Testing..." : "Test"}
          </button>
          <button
            class="text-button"
            onclick={() => void clearKey()}
            disabled={keyBusy !== null || !app.keyPresent}
          >
            {keyBusy === "clear" ? "Clearing..." : "Clear"}
          </button>
        </div>
        {#if keyMessage}
          <p class="key-message" class:error={keyTone === "error"} class:success={keyTone === "success"} role="status">
            {keyMessage}
          </p>
        {/if}
        <p class="panel-note">
          {backend
            ? "The key is stored by Marquee. It is never written to the database, the page store or logs."
            : "Keys are stored by the desktop app. This browser preview reports a clear validation error and keeps using the demo catalogue."}
        </p>
      </section>

      <section class="panel" aria-labelledby="updates-title">
        <div class="panel-head">
          <div>
            <h2 id="updates-title">Updates</h2>
            <p>Signed releases from GitHub, checked before install.</p>
          </div>
          <span class="key-status">Signed updates</span>
        </div>

        {#if !desktop}
          <div class="update-status preview" role="status">
            <span class="update-flag">DESKTOP</span>
            <span>The update check runs in the desktop app, not in this web page.</span>
          </div>
          <div class="update-actions">
            <button
              class="button-line"
              disabled
              title="Update checks run in the desktop app."
            >
              <Icon name="refresh" size={15} />
              Check for updates
            </button>
          </div>
          <p class="panel-note">
            Updates are not checked from the web page. The desktop build
            checks the signed release feed when you ask it to.
          </p>
        {:else}
          <div class="update-head">
            <div>
              <span class="update-label">Installed</span>
              <span class="update-version num">{currentVersion}</span>
            </div>
            <div class="update-head-actions">
              <button
                class="button-line"
                disabled={updateBusy}
                title={updateBusy
                  ? "An update step is already running."
                  : "Check the signed release feed for a newer version."}
                onclick={() => void checkForUpdates()}
              >
                <Icon name="refresh" size={15} />
                {updatePhase === "checking" ? "Checking..." : "Check for updates"}
              </button>
              <button
                class="button-line"
                disabled={updateBusy || probeBusy}
                title={updateBusy
                  ? "An update step is already running."
                  : probeBusy
                    ? "The feed probe is already running."
                    : "Fetch the configured feed once and show its response identifiers."}
                onclick={() => void runFeedProbe()}
              >
                <Icon name="search" size={15} />
                {probeBusy ? "Probing..." : "Run feed diagnostic"}
              </button>
            </div>
          </div>

          <div
            class="update-status"
            class:success={updateTone === "success"}
            class:warning={updateTone === "warning"}
            class:error={updateTone === "error"}
            role={updateTone === "error" ? "alert" : "status"}
            aria-live={updateTone === "error" ? "assertive" : "polite"}
          >
            <p class="update-message">{updateStatus}</p>

            {#if updatePhase === "available" && updateInfo}
              <div class="update-release">
                <div class="update-release-head">
                  <b>Marquee {updateInfo.version}</b>
                  {#if updateInfo.date}
                    <span>Published {formatReleaseDate(updateInfo.date)}</span>
                  {/if}
                </div>
                {#if updateNotes}
                  <p class="update-notes">{updateNotes}</p>
                {/if}
                <div class="update-actions">
                  <button
                    class="button-line"
                    disabled={updateBusy}
                    onclick={() => void downloadUpdate()}
                  >
                    <Icon name="download" size={15} />
                    Download update
                  </button>
                </div>
              </div>
            {/if}

            {#if updatePhase === "downloading" && updatePercent !== null}
              <div class="update-progress" aria-hidden="true">
                <i style:width="{updatePercent}%"></i>
              </div>
            {/if}

            {#if updatePhase === "ready" && updateInfo}
              <div class="update-actions">
                <button
                  class="button-line"
                  disabled={updateBusy}
                  onclick={() => void installUpdate()}
                >
                  <Icon name="check" size={15} />
                  Install and restart
                </button>
              </div>
            {/if}
          </div>

          {#if probeBusy || feedProbe || feedProbeError}
            <p class="feed-probe" role="status" aria-live="polite">
              {#if probeBusy}
                Probing the update feed...
              {:else if feedProbe}
                {describeFeedProbe(feedProbe)}
              {:else}
                Feed probe failed. {feedProbeError}
              {/if}
            </p>
          {/if}

          <p class="panel-note">
            Updates are signed and checked before install. The app reads the
            public release feed when you ask it to.
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="setup-title">
        <div class="panel-head">
          <div>
            <h2 id="setup-title">Setup and demo</h2>
            <p>Onboarding state, the demo catalogue and the first-run preview.</p>
          </div>
        </div>
        <div class="source-row">
          <span class="source-name">Onboarding complete</span>
          <span class="source-state" class:on={app.onboardingComplete}>
            {app.onboardingComplete ? "DONE" : "OPEN"}
          </span>
          <button
            class="switch"
            role="switch"
            aria-checked={app.onboardingComplete}
            aria-label="Mark onboarding complete"
            onclick={() => void app.setOnboardingComplete(!app.onboardingComplete)}
          >
            <span class="switch-thumb"></span>
          </button>
        </div>
        <div class="demo-actions">
          {#if app.liveData}
            <button class="button-line" onclick={() => app.useDemoCatalogue()}>
              <Icon name="layers" size={15} />
              Use demo catalogue
            </button>
          {:else if app.keyPresent}
            <button class="button-line" onclick={() => app.useLiveCatalogue()}>
              <Icon name="refresh" size={15} />
              Use live TMDB data
            </button>
          {/if}
          <button class="button-line" onclick={resetDemo}>
            <Icon name="refresh" size={15} />
            Reset demo data
          </button>
          <button class="button-line" onclick={() => void previewFirstRun()}>
            <Icon name="layers" size={15} />
            Preview first run
          </button>
        </div>
        <p class="panel-note">
          Preview first run clears subscriptions and local servers, then opens
          the zero-sources Home. Reset brings the demo catalogue state back.
        </p>
      </section>
    </div>

    <aside class="settings-side">
      <section class="panel" aria-labelledby="about-title">
        <div class="panel-head">
          <div>
            <h2 id="about-title">About</h2>
            <p>A cinema shelf served from your own server.</p>
          </div>
        </div>
        <div class="fact"><span>Version</span><span class="num">{app.appVersion || appInfo?.version || __APP_VERSION__}</span></div>
        <div class="fact"><span>Shell</span><span>{appInfo?.platform ?? "unavailable"}</span></div>
        <div class="fact"><span>Build</span><span>{app.demo ? "Demo catalogue" : "Live TMDB data"}</span></div>
        <div class="fact"><span>Stack</span><span>Svelte 5 web app · Rust server</span></div>
        <div class="fact"><span>Image cache</span><span class="num">{cacheValue}</span></div>
        {#if cacheStatus === "ready" && cacheStats}
          <span
            class="cache-meter"
            role="img"
            aria-label={`Image cache ${cacheUsed} of ${cacheLimit}`}
          >
            <i style:width="{cachePercent}%"></i>
          </span>
          <p class="panel-note cache-note">
            {#if cacheStats.entryCount === 0}
              Posters and logos cache on first view. Unused files expire after
              30 days.
            {:else}
              Oldest entry {formatCacheDate(cacheStats.oldestEntryAt)}. Unused
              files expire after 30 days.
            {/if}
          </p>
        {:else if cacheStatus === "preview"}
          <p class="panel-note cache-note">
            The browser preview loads TMDB artwork directly. The disk cache runs
            in the desktop app.
          </p>
        {:else if cacheStatus === "error"}
          <p class="panel-note cache-note">
            The cache stat could not be read. Artwork still loads from TMDB.
          </p>
        {/if}
        <p class="panel-note about-note">
          Library browsing, playback, extensions and updates appear in this
          interface. The server implements commands slice by slice and says
          so when one is not ready yet. Trakt and AniList are not included.
        </p>
      </section>

      <section class="panel" aria-labelledby="attribution-title">
        <div class="panel-head">
          <div>
            <h2 id="attribution-title">Data and attribution</h2>
            <p>Where the metadata comes from.</p>
          </div>
        </div>
        <div class="attribution-row">
          <span class="tmdb-badge">TMDB</span>
          <p>
            This product uses the TMDB API but is not endorsed or certified by
            TMDB. Availability data by JustWatch.
          </p>
        </div>
        <p class="panel-note">
          {app.demo
            ? "Demo metadata lives in the frontend. No TMDB request is made in demo mode."
            : "TMDB requests run on the server. The key stays in the server secret store."}
        </p>
      </section>

      {#if desktop}
        <section class="panel" aria-labelledby="native-licenses-title">
          <div class="panel-head">
            <div>
              <h2 id="native-licenses-title">Third-party licenses</h2>
              <p>Native playback libraries and their notices.</p>
            </div>
          </div>
          <ThirdPartyLicenses />
        </section>
      {:else}
        <section class="panel" aria-labelledby="native-licenses-title">
          <div class="panel-head">
            <div>
              <h2 id="native-licenses-title">Third-party licenses</h2>
              <p>Notices for components used in this build.</p>
            </div>
          </div>
          <p class="panel-note">
            Playback in this build runs in the browser. Desktop native playback
            components are not part of this build, so they are not listed here.
          </p>
        </section>
      {/if}
    </aside>
  </div>

  <AttributionFooter flush />
</div>

<style>
  .settings-head {
    margin-bottom: 24px;
  }

  .eyebrow-row {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .demo-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 2px 8px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    color: var(--ink-2);
    font-size: 11px;
    font-weight: 600;
  }

  .demo-chip.live {
    border-color: var(--ink-2);
    color: var(--ink);
  }

  .subtitle {
    margin-top: 6px;
    color: var(--ink-2);
    font-size: 15px;
  }

  .settings-layout {
    display: flex;
    gap: 28px;
    align-items: flex-start;
  }

  .settings-main {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: 16px;
    max-width: 760px;
    min-width: 0;
  }

  .settings-side {
    display: flex;
    flex: none;
    flex-direction: column;
    gap: 16px;
    width: 330px;
    max-height: calc(100vh - 90px);
    overflow-y: auto;
    overscroll-behavior: contain;
    position: sticky;
    top: 72px;
  }

  .panel {
    padding: 20px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--panel);
  }

  .panel-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    margin-bottom: 14px;
  }

  .panel-head h2 {
    font-size: 15px;
    font-weight: 600;
  }

  .panel-head p {
    margin-top: 2px;
    color: var(--muted);
    font-size: 13px;
  }

  .state-summary,
  .key-status {
    flex: none;
    color: var(--muted);
    font-size: 13px;
    text-align: right;
  }

  .panel-note {
    margin-top: 12px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .theme-row {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 10px;
  }

  .theme-card {
    display: flex;
    flex-direction: column;
    gap: 8px;
    align-items: flex-start;
    min-height: 112px;
    padding: 12px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-2);
    text-align: left;
  }

  .theme-card.active {
    border-color: var(--ink-2);
  }

  .theme-card:disabled {
    cursor: default;
    opacity: 0.55;
  }

  .theme-swatch {
    display: block;
    width: 100%;
    height: 34px;
    border-radius: 7px;
    border: 1px solid var(--line);
  }

  .theme-swatch.dark {
    background: linear-gradient(120deg, #0c0906, #2a1a0c 58%, #8a4e1b);
  }

  .theme-swatch.light {
    background: linear-gradient(120deg, #f7efe3, #d8c9b4);
  }

  .theme-swatch.system {
    background: linear-gradient(120deg, #0c0906 50%, #f7efe3 50%);
  }

  .theme-copy {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .theme-copy b {
    font-size: 13px;
    font-weight: 600;
  }

  .theme-copy span {
    color: var(--muted);
    font-size: 13px;
    line-height: 1.4;
  }

  .selected {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--ink-2);
    font-size: 11px;
    font-weight: 600;
  }

  .field {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 12px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    background: var(--bg);
  }

  .field-icon {
    flex: none;
    color: var(--muted);
  }

  .field-label {
    color: var(--ink-2);
    font-size: 13px;
    font-weight: 500;
  }

  select,
  input {
    flex: 1;
    min-width: 0;
    border: 0;
    outline: none;
    background: transparent;
    color: var(--ink);
    font-family: var(--font-ui);
    font-size: 13px;
    text-align: right;
  }

  select {
    cursor: pointer;
  }

  select option {
    background: var(--panel);
    color: var(--ink);
  }

  .key-field input::placeholder {
    color: var(--muted);
    text-align: left;
  }

  .server-card {
    padding: 12px 0;
    border-top: 1px solid var(--line);
  }

  .server-card:first-of-type {
    border-top: 0;
    padding-top: 0;
  }

  .server-main {
    display: flex;
    align-items: center;
    gap: 12px;
  }

  .server-logo {
    display: grid;
    flex: none;
    place-items: center;
    width: 40px;
    height: 40px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    background: var(--bg-2);
  }

  .server-copy {
    display: flex;
    flex: 1;
    flex-direction: column;
    min-width: 0;
  }

  .server-copy b {
    overflow: hidden;
    font-size: 13px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .server-copy span {
    overflow: hidden;
    color: var(--muted);
    font-size: 12px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .server-state {
    flex: none;
    color: #d6a15a;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.06em;
  }

  .server-state.on {
    color: var(--ink-2);
  }

  .server-actions {
    display: flex;
    gap: 16px;
    margin-top: 8px;
    padding-left: 52px;
  }

  .server-actions button:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .text-button.danger:hover:not(:disabled) {
    color: #e7a08b;
  }

  .pin-block {
    margin-top: 14px;
    padding: 14px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--bg-2);
  }

  .pin-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
  }

  .pin-head b {
    display: block;
    font-size: 14px;
  }

  .pin-head span {
    display: block;
    margin-top: 3px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.45;
  }

  .pin-help {
    margin-top: 10px;
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.55;
  }

  .pin-code {
    margin-top: 10px;
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.6;
  }

  .pin-code-value {
    color: var(--ink);
    font-family: ui-monospace, SFMono-Regular, Consolas, monospace;
    font-size: 22px;
    letter-spacing: 0.18em;
  }

  .pin-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 12px;
    margin-top: 12px;
  }

  .pin-wait {
    color: var(--muted);
    font-size: 12px;
  }

  .server-form {
    margin-top: 12px;
    padding-top: 12px;
    border-top: 1px solid var(--line);
  }

  .server-form .field + .field {
    margin-top: 8px;
  }

  .token-help {
    margin-top: 9px;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .private-grant {
    margin-top: 10px;
    padding: 12px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    background: var(--bg-2);
  }

  .private-grant p {
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.5;
  }

  .grant-check {
    display: flex;
    align-items: flex-start;
    gap: 9px;
    margin-top: 9px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.45;
  }

  .grant-check input {
    flex: none;
    width: 14px;
    height: 14px;
    margin-top: 2px;
    accent-color: var(--ember);
  }

  .http-warning {
    margin-top: 9px;
    padding-top: 9px;
    border-top: 1px solid var(--line);
    color: #d6a15a;
    font-size: 12px;
    line-height: 1.45;
  }

  .preview-switch {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    margin-top: 14px;
    padding-top: 12px;
    border-top: 1px solid var(--line);
    color: var(--muted);
    font-size: 12px;
  }

  .preview-switch button {
    padding: 4px 9px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    color: var(--muted);
    font-size: 11px;
    font-weight: 600;
  }

  .preview-switch button.active {
    border-color: var(--ink-2);
    color: var(--ink);
  }

  .key-actions {
    display: flex;
    align-items: center;
    gap: 14px;
    margin-top: 10px;
  }

  .key-actions button:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .text-button {
    color: var(--muted);
    font-size: 13px;
    font-weight: 500;
  }

  .text-button:hover:not(:disabled) {
    color: var(--ink);
  }

  .key-message {
    margin-top: 8px;
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.5;
  }

  .key-message.error {
    color: #e7a08b;
  }

  .key-message.success {
    color: #b7d6a8;
  }

  .update-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .update-head-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
  }

  .feed-probe {
    margin-top: 10px;
    color: var(--muted);
    font-family: ui-monospace, SFMono-Regular, Consolas, monospace;
    font-size: 12px;
    line-height: 1.5;
    overflow-wrap: anywhere;
    user-select: text;
  }

  .update-label {
    display: block;
    color: var(--muted);
    font-size: 12px;
  }

  .update-version {
    display: block;
    color: var(--ink);
    font-size: 18px;
    font-weight: 600;
  }

  .update-status {
    margin-top: 14px;
    padding: 12px 14px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-2);
  }

  .update-status.preview {
    display: flex;
    align-items: baseline;
    gap: 10px;
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.5;
  }

  .update-flag {
    flex: none;
    color: var(--muted);
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.1em;
  }

  .update-status.warning,
  .update-status.success,
  .update-status.error {
    border-color: var(--line-strong);
  }

  .update-message {
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.5;
  }

  .update-status.success .update-message {
    color: #b7d6a8;
  }

  .update-status.error .update-message {
    color: #e7a08b;
  }

  .update-release {
    margin-top: 10px;
  }

  .update-release-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 8px;
  }

  .update-release-head b {
    color: var(--ink);
    font-size: 14px;
  }

  .update-release-head span {
    color: var(--muted);
    font-size: 12px;
  }

  .update-notes {
    margin-top: 6px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .update-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 10px;
  }

  .update-actions button:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .update-head button:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .update-progress {
    height: 4px;
    margin-top: 10px;
    overflow: hidden;
    border-radius: 4px;
    background: var(--line);
  }

  .update-progress i {
    display: block;
    height: 100%;
    border-radius: 4px;
    background: var(--ember);
  }

  .source-group h3 {
    margin: 6px 0 4px;
    color: var(--ink-2);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.12em;
  }

  .source-group + .source-group {
    margin-top: 14px;
    padding-top: 8px;
    border-top: 1px solid var(--line);
  }

  .source-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 7px 0;
  }

  .source-logo {
    display: flex;
    flex: none;
    align-items: center;
    justify-content: center;
    width: 112px;
    height: 34px;
    padding: 0 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: rgb(247 239 227 / 0.04);
    --provider-filter: brightness(0) invert(1);
    --provider-opacity: 0.9;
    --provider-label: var(--ink-2);
    transition:
      background-color 150ms ease-out,
      border-color 150ms ease-out;
  }

  /* The same lift as the Home source strip: the resting tile inverts every
     logo to white, and the hover tile goes light so the original colours of a
     dark logo such as Apple TV+ are readable. */
  .source-row:hover .source-logo,
  .source-row:focus-within .source-logo {
    border-color: #ddd0bb;
    background: #f7efe3;
    --provider-filter: none;
    --provider-opacity: 1;
    --provider-label: #171209;
  }

  .source-name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    font-size: 13px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .source-state {
    flex: none;
    min-width: 42px;
    margin-left: auto;
    color: var(--muted);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-align: right;
  }

  .source-state.on {
    color: var(--ink-2);
  }

  .switch {
    position: relative;
    flex: none;
    width: 36px;
    height: 20px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    background: var(--bg);
    transition:
      background-color 150ms ease-out,
      border-color 150ms ease-out;
  }

  .switch[aria-checked="true"] {
    background: var(--ink);
    border-color: var(--ink);
  }

  .switch-thumb {
    position: absolute;
    top: 2px;
    left: 2px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: var(--muted);
    transition:
      transform 150ms ease-out,
      background-color 150ms ease-out;
  }

  .switch[aria-checked="true"] .switch-thumb {
    background: var(--bg);
    transform: translateX(16px);
  }

  .demo-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 12px;
  }

  .fact {
    display: flex;
    justify-content: space-between;
    gap: 14px;
    padding: 7px 0;
    border-bottom: 1px solid var(--line);
    font-size: 13px;
  }

  .fact:last-of-type {
    border-bottom: 0;
  }

  .fact span:first-child {
    color: var(--muted);
  }

  .fact span:last-child {
    text-align: right;
  }

  .about-note {
    margin-top: 10px;
  }

  .cache-meter {
    display: block;
    height: 3px;
    margin: 2px 0 8px;
    overflow: hidden;
    border-radius: 3px;
    background: var(--line);
  }

  .cache-meter i {
    display: block;
    height: 100%;
    border-radius: 3px;
    background: var(--ember);
  }

  .cache-note {
    margin-top: 2px;
  }

  .attribution-row {
    display: flex;
    gap: 12px;
    align-items: flex-start;
  }

  .attribution-row p {
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .tmdb-badge {
    flex: none;
    padding: 3px 7px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    color: var(--ink);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.1em;
  }

  @media (max-width: 1220px) {
    .settings-layout {
      flex-direction: column;
    }

    .settings-main {
      max-width: none;
      width: 100%;
    }

    .settings-side {
      position: static;
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      width: 100%;
    }

    .page-title {
      font-size: 48px;
    }
  }

  @media (max-width: 760px) {
    .theme-row,
    .settings-side {
      grid-template-columns: 1fr;
    }
  }
</style>
