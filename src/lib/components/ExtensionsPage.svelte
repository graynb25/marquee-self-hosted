<script lang="ts">
  import { onMount } from "svelte";
  import {
    apiErrorCode,
    aetherPackImport,
    aetherPackUpload,
    cloudstreamImport,
    cloudstreamPreview,
    describeApiError,
    extensionHealth,
    extensionInspect,
    extensionInstall,
    extensionList,
    extensionLogs,    extensionRemove,
    extensionRun,
    extensionToggle,
    forkRegistryImport,
    forkRegistryPreview,
    isOfflineError,
    previewCommunityInspection,
    stremioAddonAdd,
    stremioAddonHealth,
    stremioAddonList,
    stremioAddonRemove,
    stremioAddonToggle,
    type ExtensionCatalogItem,
    type ExtensionHealth,
    type ExtensionInfo,
    type ExtensionInspect,
    type ExtensionLogEntry,
    type ExtensionRunResult,
    type CloudstreamEntryPreview,
    type CloudstreamPreview,
    type ForkRegistryPreview,
    type StremioAddonHealth,
    type StremioAddonInfo,
  } from "../api";
  import { formatHistoryWhen, formatRuntime } from "../format";
  import { hasBackend, isTauri } from "../ipc";
  import { aetherMarks, isAetherExtension, validateAetherPackSource } from "../aether";
  import { isCloudstreamExtension, validateCloudstreamSource } from "../cloudstream";
  import { validateForkRegistrySource } from "../fork";
  import { stremioHostOf, validateStremioManifestUrl } from "../stremio";
  import Artwork from "./Artwork.svelte";
  import DataNotice from "./DataNotice.svelte";
  import Icon from "./Icon.svelte";
  import PermissionSheet from "./PermissionSheet.svelte";
  import StremioPermissionSheet from "./StremioPermissionSheet.svelte";

  let extensions = $state<ExtensionInfo[]>([]);
  let loadState = $state<"loading" | "ready" | "error">("loading");
  let loadError = $state("");
  let loadOffline = $state(false);
  let healthBusy = $state<string | null>(null);
  let catalogBusy = $state<string | null>(null);
  let toggleBusy = $state<string | null>(null);
  let pendingRemoveId = $state<string | null>(null);
  let logsBusy = $state(false);
  let logsOpen = $state(false);
  let logs = $state<ExtensionLogEntry[]>([]);
  let logsError = $state("");
  let logTargetId = $state<string | null>(null);
  let catalog = $state<ExtensionRunResult | null>(null);
  let message = $state("");
  let messageTone = $state<"info" | "success" | "error">("info");
  let inspection = $state<ExtensionInspect | null>(null);
  let sheetPreview = $state(false);
  let inspectBusy = $state(false);
  let installBusy = $state(false);
  let installError = $state("");
  let stremioAddons = $state<StremioAddonInfo[]>([]);
  let stremioState = $state<"loading" | "ready" | "error">("loading");
  let stremioError = $state("");
  let stremioOffline = $state(false);
  let manifestUrl = $state("");
  let manifestError = $state("");
  let stremioSheetUrl = $state<string | null>(null);
  let stremioSheetHost = $state("");
  let stremioSheetPreview = $state(false);
  let stremioInstallBusy = $state(false);
  let stremioInstallError = $state("");
  let stremioMessage = $state("");
  let stremioTone = $state<"info" | "success" | "error">("info");
  let stremioHealthBusy = $state<string | null>(null);
  let stremioToggleBusy = $state<string | null>(null);
  let stremioPendingRemove = $state<string | null>(null);
  let stremioHealth = $state<Record<string, StremioAddonHealth | null>>({});
  let stremioLogOpen = $state<string | null>(null);
  let aetherSource = $state("");
  let aetherError = $state("");
  let aetherBusy = $state(false);
  let aetherMessage = $state("");
  let aetherTone = $state<"info" | "success" | "error">("info");
  let forkSource = $state("");
  let forkError = $state("");
  let forkBusy = $state(false);
  let forkPreview = $state<ForkRegistryPreview | null>(null);
  let forkConsent = $state(false);
  let forkMessage = $state("");
  let forkTone = $state<"info" | "success" | "error">("info");
  let cloudSource = $state("");
  let cloudError = $state("");
  let cloudBusy = $state(false);
  let cloudPreview = $state<CloudstreamPreview | null>(null);
  let cloudConsent = $state(false);
  let cloudMessage = $state("");
  let cloudTone = $state<"info" | "success" | "error">("info");
  const desktop = $derived(isTauri());
  const backend = $derived(hasBackend());
  const logTarget = $derived(
    extensions.find((extension) => extension.id === logTargetId) ?? extensions[0] ?? null,
  );
  const catalogExtension = $derived(
    extensions.find((extension) => extension.id === catalog?.extensionId) ?? null,
  );
  const logCount = $derived(logs.length);

  onMount(() => {
    void load();
    void loadStremio();
  });

  async function load(): Promise<void> {
    loadState = "loading";
    loadError = "";
    loadOffline = false;
    try {
      extensions = await extensionList();
      const first = extensions[0];
      logTargetId = first?.id ?? null;
      loadState = "ready";
      if (first) void loadLogs(first.id, false);
    } catch (error) {
      loadError = describeApiError(error);
      loadOffline = isOfflineError(error);
      loadState = "error";
    }
  }

  async function loadStremio(): Promise<void> {
    stremioState = "loading";
    stremioError = "";
    stremioOffline = false;
    try {
      stremioAddons = await stremioAddonList();
      stremioState = "ready";
    } catch (error) {
      stremioError = describeApiError(error);
      stremioOffline = apiErrorCode(error) === "NETWORK_OFFLINE";
      stremioState = "error";
    }
  }

  function reviewStremioManifest(): void {
    manifestError = "";
    stremioInstallError = "";
    const localError = validateStremioManifestUrl(manifestUrl);
    if (localError) {
      manifestError = localError;
      return;
    }
    const trimmed = manifestUrl.trim();
    const host = stremioHostOf(trimmed) ?? trimmed;
    if (!backend) {
      stremioSheetUrl = trimmed;
      stremioSheetHost = host;
      stremioSheetPreview = true;
      stremioInstallError = "";
      return;
    }
    stremioSheetUrl = trimmed;
    stremioSheetHost = host;
    stremioSheetPreview = false;
    stremioInstallError = "";
  }

  function closeStremioSheet(): void {
    if (stremioInstallBusy) return;
    stremioSheetUrl = null;
    stremioSheetHost = "";
    stremioSheetPreview = false;
    stremioInstallError = "";
  }

  async function installStremioAddon(): Promise<void> {
    if (!stremioSheetUrl) return;
    if (!backend) {
      stremioInstallError =
        "Adding an addon runs in the desktop app. This preview does not fetch manifests or write the SQLite store.";
      return;
    }
    stremioInstallBusy = true;
    stremioInstallError = "";
    try {
      const installed = await stremioAddonAdd(stremioSheetUrl);
      stremioAddons = await stremioAddonList();
      stremioSheetUrl = null;
      stremioSheetHost = "";
      stremioSheetPreview = false;
      manifestUrl = "";
      manifestError = "";
      if (installed.resources.includes("stream")) {
        stremioMessage = `Installed ${installed.name} v${installed.version}. It is enabled and will be queried for streams.`;
      } else {
        stremioMessage = `Installed ${installed.name} v${installed.version}. It is catalog only, so it never returns streams in detail.`;
      }
      stremioTone = "success";
    } catch (error) {
      stremioInstallError = describeApiError(error);
    } finally {
      stremioInstallBusy = false;
    }
  }

  async function toggleStremioAddon(addon: StremioAddonInfo): Promise<void> {
    stremioToggleBusy = addon.id;
    stremioMessage = "";
    try {
      const updated = await stremioAddonToggle(addon.id, !addon.enabled);
      stremioAddons = stremioAddons.map((entry) =>
        entry.id === updated.id ? updated : entry,
      );
      stremioMessage = backend
        ? `${updated.name} ${updated.enabled ? "enabled" : "disabled"}.`
        : `Preview only: ${updated.name} ${updated.enabled ? "enabled" : "disabled"} on this page.`;
      stremioTone = "info";
    } catch (error) {
      stremioMessage = describeApiError(error);
      stremioTone = "error";
    } finally {
      stremioToggleBusy = null;
    }
  }

  async function removeStremioAddon(addon: StremioAddonInfo): Promise<void> {
    if (stremioPendingRemove !== addon.id) {
      stremioPendingRemove = addon.id;
      return;
    }
    stremioMessage = "";
    if (!backend) {
      stremioMessage = "Removing an addon runs in the desktop app.";
      stremioTone = "error";
      stremioPendingRemove = null;
      return;
    }
    try {
      await stremioAddonRemove(addon.id);
      stremioAddons = await stremioAddonList();
      stremioPendingRemove = null;
      if (stremioLogOpen === addon.id) stremioLogOpen = null;
      const remaining = { ...stremioHealth };
      delete remaining[addon.id];
      stremioHealth = remaining;
      stremioMessage = `Removed ${addon.name}. Its row and logs were deleted.`;
      stremioTone = "success";
    } catch (error) {
      stremioMessage = describeApiError(error);
      stremioTone = "error";
    }
  }

  async function checkStremioHealth(addon: StremioAddonInfo): Promise<void> {
    stremioHealthBusy = addon.id;
    stremioMessage = "";
    try {
      const health = await stremioAddonHealth(addon.id);
      stremioHealth = { ...stremioHealth, [addon.id]: health };
      stremioMessage = health.ok
        ? `Health check passed in ${health.durationMs} ms. ${health.message}`
        : `Health check failed. ${health.message}`;
      stremioTone = health.ok ? "success" : "error";
    } catch (error) {
      stremioMessage = describeApiError(error);
      stremioTone = "error";
    } finally {
      stremioHealthBusy = null;
    }
  }

  function toggleStremioLog(addonId: string): void {
    stremioLogOpen = stremioLogOpen === addonId ? null : addonId;
  }

  function stremioHealthLine(health: StremioAddonHealth | null | undefined): string {
    if (!health) return "No health check yet.";
    const when = formatHistoryWhen(health.checkedAt);
    return health.ok
      ? `Passed in ${health.durationMs} ms - ${when}. ${health.message}`
      : `Failed - ${when}. ${health.message}`;
  }

  async function importAetherPack(): Promise<void> {
    aetherError = "";
    aetherMessage = "";
    if (!backend) {
      aetherError =
        "Aether pack import runs in the desktop app. This preview does not fetch pack URLs or write the SQLite store.";
      return;
    }
    const localError = validateAetherPackSource(aetherSource);
    if (localError) {
      aetherError = localError;
      return;
    }
    aetherBusy = true;
    try {
      const result = await aetherPackImport(aetherSource.trim());
      extensions = await extensionList();
      const installedNames = result.installed.join(", ");
      aetherMessage =
        result.dropped > 0
          ? `Installed ${result.installed.length} Aether source${result.installed.length === 1 ? "" : "s"} disabled by default (${installedNames}). Dropped ${result.dropped} bad entr${result.dropped === 1 ? "y" : "ies"}. See the log.`
          : `Installed ${result.installed.length} Aether source${result.installed.length === 1 ? "" : "s"} disabled by default (${installedNames}). Enable one in the list above to query it.`;
      aetherTone = "success";
      aetherSource = "";
      if (result.warnings.length > 0) {
        aetherMessage += ` ${result.warnings.slice(0, 2).join(" ")}`;
      }
    } catch (error) {
      aetherError = describeApiError(error);
    } finally {
      aetherBusy = false;
    }
  }

  async function importAetherFile(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    aetherError = "";
    aetherMessage = "";
    aetherBusy = true;
    try {
      const bytes = new Uint8Array(await file.arrayBuffer());
      const result = await aetherPackUpload(bytes);
      extensions = await extensionList();
      const installedNames = result.installed.join(", ");
      aetherMessage =
        result.dropped > 0
          ? `Installed ${result.installed.length} Aether source${result.installed.length === 1 ? "" : "s"} disabled by default (${installedNames}). Dropped ${result.dropped} bad entr${result.dropped === 1 ? "y" : "ies"}. See the log.`
          : `Installed ${result.installed.length} Aether source${result.installed.length === 1 ? "" : "s"} disabled by default (${installedNames}). Enable one in the list above to query it.`;
      aetherTone = "success";
      if (result.warnings.length > 0) {
        aetherMessage += ` ${result.warnings.slice(0, 2).join(" ")}`;
      }
    } catch (error) {
      aetherError = describeApiError(error);
    } finally {
      aetherBusy = false;
      input.value = "";
    }
  }

  async function previewForkRegistry(): Promise<void> {
    forkError = "";
    forkMessage = "";
    forkPreview = null;
    const localError = validateForkRegistrySource(forkSource);
    if (localError) {
      forkError = localError;
      return;
    }
    forkBusy = true;
    try {
      forkPreview = await forkRegistryPreview(forkSource.trim());
      forkConsent = false;
      if (forkPreview.sources.length === 0) {
        forkMessage = "That registry published no entries. Try a pack JSON or .mqx file instead.";
        forkTone = "info";
      }
    } catch (error) {
      forkError = describeApiError(error);
    } finally {
      forkBusy = false;
    }
  }

  async function importForkRegistry(): Promise<void> {
    forkError = "";
    forkMessage = "";
    if (!backend) {
      forkError =
        "Fork registry import runs in the desktop app. This preview shows sample entries and writes nothing.";
      return;
    }
    if (!forkPreview || !forkConsent) return;
    forkBusy = true;
    try {
      const result = await forkRegistryImport(forkSource.trim());
      extensions = await extensionList();
      const usable = forkPreview.sources.filter((entry) => entry.installable).length;
      forkMessage =
        `Installed ${result.installed.length} of ${usable} usable fork ${usable === 1 ? "entry" : "entries"} disabled by default. Dropped ${result.dropped} bad ${result.dropped === 1 ? "entry" : "entries"}. Enable one in the list above to query it.`;
      forkTone = "success";
      forkPreview = null;
      forkConsent = false;
      forkSource = "";
      if (result.warnings.length > 0) {
        forkMessage += ` ${result.warnings.slice(0, 2).join(" ")}`;
      }
    } catch (error) {
      forkError = describeApiError(error);
    } finally {
      forkBusy = false;
    }
  }

  async function previewCloudstreamList(): Promise<void> {
    cloudError = "";
    cloudMessage = "";
    cloudPreview = null;
    const localError = validateCloudstreamSource(cloudSource);
    if (localError) {
      cloudError = localError;
      return;
    }
    cloudBusy = true;
    try {
      cloudPreview = await cloudstreamPreview(cloudSource.trim());
      cloudConsent = false;
      if (cloudPreview.entries.length === 0) {
        cloudMessage = "That list published no rows. Try a pack JSON or .mqx file instead.";
        cloudTone = "info";
      }
    } catch (error) {
      cloudError = describeApiError(error);
    } finally {
      cloudBusy = false;
    }
  }

  async function importCloudstreamList(): Promise<void> {
    cloudError = "";
    cloudMessage = "";
    if (!backend) {
      cloudError =
        "CloudStream import runs in the desktop app. This preview lists sample rows and writes nothing.";
      return;
    }
    if (!cloudPreview || !cloudConsent) return;
    cloudBusy = true;
    try {
      const result = await cloudstreamImport(cloudSource.trim(), true);
      extensions = await extensionList();
      const usable = cloudPreview.entries.filter((entry) => entry.installable).length;
      cloudMessage =
        `Installed ${result.installed.length} of ${usable} usable CloudStream ${usable === 1 ? "entry" : "entries"} disabled by default. Dropped ${result.dropped} bad ${result.dropped === 1 ? "entry" : "entries"}. Enable one in the list above to query it.`;
      cloudTone = "success";
      cloudPreview = null;
      cloudConsent = false;
      cloudSource = "";
      if (result.warnings.length > 0) {
        cloudMessage += ` ${result.warnings.slice(0, 2).join(" ")}`;
      }
    } catch (error) {
      cloudError = describeApiError(error);
    } finally {
      cloudBusy = false;
    }
  }

  async function inspectPackage(event: Event): Promise<void> {
    if (inspectBusy) return;
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    installError = "";
    message = "";
    inspectBusy = true;
    try {
      const bytes = new Uint8Array(await file.arrayBuffer());
      inspection = await extensionInspect(bytes);
      sheetPreview = false;
    } catch (error) {
      installError = describeApiError(error);
      message = installError;
      messageTone = "error";
    } finally {
      inspectBusy = false;
      input.value = "";
    }
  }

  function openPreviewSheet(): void {
    inspection = previewCommunityInspection();
    sheetPreview = true;
    installError = "";
  }

  function closeSheet(): void {
    if (installBusy) return;
    inspection = null;
    sheetPreview = false;
    installError = "";
  }

  async function installPackage(): Promise<void> {
    if (!inspection) return;
    if (!backend) {
      installError = "No server is reachable. Start Marquee Self-Hosted, then try again.";
      return;
    }
    const wasUpdate = inspection.existingId !== null;
    const name = inspection.name;
    installBusy = true;
    installError = "";
    try {
      const installed = await extensionInstall(inspection.token, true);
      extensions = await extensionList();
      logTargetId = installed.id;
      inspection = null;
      sheetPreview = false;
      message = wasUpdate
        ? `Updated ${name} to v${installed.version}. Extension storage and logs were preserved.`
        : `Installed ${name} v${installed.version}. It is enabled and runs in the QuickJS sandbox.`;
      messageTone = "success";
      await loadLogs(installed.id, false);
    } catch (error) {
      installError = describeApiError(error);
    } finally {
      installBusy = false;
    }
  }

  async function toggleExtension(extension: ExtensionInfo): Promise<void> {
    toggleBusy = extension.id;
    message = "";
    try {
      const updated = await extensionToggle(extension.id, !extension.enabled);
      extensions = extensions.map((entry) => (entry.id === updated.id ? updated : entry));
      message = backend
        ? `${updated.name} ${updated.enabled ? "enabled" : "disabled"}.`
        : `Preview only: ${updated.name} ${updated.enabled ? "enabled" : "disabled"} on this page.`;
      messageTone = "info";
    } catch (error) {
      message = describeApiError(error);
      messageTone = "error";
    } finally {
      toggleBusy = null;
    }
  }

  async function removeExtension(extension: ExtensionInfo): Promise<void> {
    if (pendingRemoveId !== extension.id) {
      pendingRemoveId = extension.id;
      return;
    }
    message = "";
    if (!backend) {
      extensions = extensions.filter((entry) => entry.id !== extension.id);
      pendingRemoveId = null;
      message = `Preview only: ${extension.name} was removed from this page. The sample row returns on reload.`;
      messageTone = "info";
      return;
    }
    try {
      await extensionRemove(extension.id);
      extensions = await extensionList();
      pendingRemoveId = null;
      logTargetId = extensions[0]?.id ?? null;
      logs = [];
      logsOpen = false;
      message = `Removed ${extension.name}. Its storage and logs were deleted.`;
      messageTone = "success";
    } catch (error) {
      message = describeApiError(error);
      messageTone = "error";
    }
  }

  async function checkHealth(extension: ExtensionInfo): Promise<void> {
    healthBusy = extension.id;
    message = "";
    try {
      const health = await extensionHealth(extension.id);
      extensions = extensions.map((entry) =>
        entry.id === extension.id
          ? {
              ...entry,
              lastHealth: health,
              lastError: health.ok ? null : health.message,
            }
          : entry,
      );
      message = health.ok
        ? `Health check passed in ${health.durationMs} ms. ${health.message}`
        : `Health check failed. ${health.message}`;
      messageTone = health.ok ? "success" : "error";
      if (logTargetId === extension.id) await loadLogs(extension.id, false);
    } catch (error) {
      message = describeApiError(error);
      messageTone = "error";
    } finally {
      healthBusy = null;
    }
  }

  async function testCatalog(extension: ExtensionInfo): Promise<void> {
    catalogBusy = extension.id;
    message = "";
    try {
      const result = await extensionRun(extension.id, "catalog.list", {});
      catalog = result;
      message =
        result.dropped > 0
          ? `${extension.name} returned ${result.items.length} legal items and dropped ${result.dropped} bad rows. See the log.`
          : `${extension.name} returned ${result.items.length} legal items. Every row passed boundary validation.`;
      messageTone = "success";
      if (logTargetId === extension.id) await loadLogs(extension.id, false);
    } catch (error) {
      message = describeApiError(error);
      messageTone = "error";
    } finally {
      catalogBusy = null;
    }
  }

  async function openLogs(extension: ExtensionInfo): Promise<void> {
    logTargetId = extension.id;
    logsOpen = true;
    await loadLogs(extension.id, true);
  }

  async function toggleLogs(): Promise<void> {
    if (!logTarget) return;
    logsOpen = !logsOpen;
    if (logsOpen) await loadLogs(logTarget.id, true);
  }

  async function loadLogs(extensionId: string, announce: boolean): Promise<void> {
    logsBusy = true;
    logsError = "";
    try {
      logs = await extensionLogs(extensionId, 50);
      if (announce) {
        message = logs.length === 0 ? "No log lines yet." : `${logs.length} log lines loaded.`;
        messageTone = "info";
      }
    } catch (error) {
      logsError = describeApiError(error);
    } finally {
      logsBusy = false;
    }
  }

  function trustLabel(trust: ExtensionInfo["trust"]): string {
    switch (trust) {
      case "builtin":
        return "Built in";
      case "verified":
        return "Verified";
      case "community":
        return "Unsigned";
      default:
        return "Local";
    }
  }

  function sourceLabel(extension: ExtensionInfo): string {
    return extension.source === "builtin" ? "Compiled in" : "Sideloaded .mqx";
  }

  function legalLabel(kind: string): string {
    switch (kind) {
      case "public-domain":
        return "Public domain";
      case "creative-commons":
        return "Creative Commons";
      case "user-library":
        return "User library";
      case "official-free":
        return "Official free";
      case "local-files":
        return "Local files";
      case "third-party-explicit":
        return "Third party explicit";
      default:
        return "Unknown";
    }
  }

  function capabilityLabel(capability: string): string {
    if (capability === "pstream") return "Pstream";
    return capability.charAt(0).toUpperCase() + capability.slice(1);
  }

  function cloudstreamKindLabel(kind: CloudstreamEntryPreview["kind"]): string {
    if (kind === "installer") return "Installer";
    if (kind === "unsupported") return "Unsupported";
    return "Source";
  }

  function pickerSourceLabel(extension: ExtensionInfo): string {
    if (isCloudstreamExtension(extension)) return "CloudStream";
    if (isAetherExtension(extension)) return "Aether";
    if (extension.capabilities.includes("pstream")) return "P-Stream";
    return "Extension";
  }

  function pickerMarks(extension: ExtensionInfo): string[] {
    return aetherMarks(extension.aether ?? null);
  }

  function hasCatalog(extension: ExtensionInfo): boolean {
    return extension.capabilities.includes("catalog");
  }

  function itemYear(item: ExtensionCatalogItem): string {
    return item.year && item.year > 0 ? String(item.year) : "Year unknown";
  }

  function itemKind(item: ExtensionCatalogItem): string {
    switch (item.kind) {
      case "movie":
        return "Film";
      case "series":
        return "Series";
      case "clip":
        return "Clip";
      default:
        return "Item";
    }
  }

  function itemRuntime(item: ExtensionCatalogItem): string {
    if (!item.runtimeSec || item.runtimeSec <= 0) return "Runtime unknown";
    return formatRuntime(Math.max(1, Math.round(item.runtimeSec / 60)));
  }

  function healthLine(health: ExtensionHealth | null): string {
    if (!health) return "No health check yet.";
    const when = formatHistoryWhen(health.checkedAt);
    return health.ok
      ? `Passed in ${health.durationMs} ms - ${when}. ${health.message}`
      : `Failed - ${when}. ${health.message}`;
  }

  function hostOf(value: string): string {
    try {
      return new URL(value).hostname;
    } catch {
      return value;
    }
  }

  function isCatalogOnly(addon: StremioAddonInfo): boolean {
    return !addon.resources.includes("stream");
  }
</script>

<div class="page">
  <header class="extensions-head">
    <div>
      <div class="eyebrow-row">
        <p class="eyebrow">Sources</p>
        <span class="demo-chip" class:live={backend}>
          <Icon name="info" size={13} />
          {backend ? "Server host" : "Preview data"}
        </span>
      </div>
      <h1 class="page-title">Extensions</h1>
      <p class="subtitle">
        A narrow QuickJS host for legal catalogues, metadata, stream and pstream plans.
      </p>
    </div>
  </header>

  {#if !backend}
    <div class="page-notice">
      <DataNotice
        tone="info"
        title="Preview data"
        body="This browser preview shows the built-in Public Domain package and an unsigned community sample. The file picker, permission consent, SQLite install and DPAPI storage run in the desktop app. No .mqx file is read here and no install happens in the browser."
      />
    </div>
  {/if}

  {#if loadState === "error"}
    <div class="page-notice">
      <DataNotice
        title={loadOffline ? "You are offline" : "Extensions could not load"}
        body={loadError}
        actionLabel="Retry"
        onAction={() => void load()}
      />
    </div>
  {/if}

  <div class="extensions-layout">
    <div class="extensions-main">
      <section class="panel" aria-labelledby="installed-title">
        <div class="panel-head">
          <div>
            <h2 id="installed-title">Installed extensions</h2>
            <p>Packages are stored in SQLite and run in a fresh QuickJS context per call. Everyone can list, toggle, play, check health, verify and read logs. Only the install owner can install, remove or import, and the server checks that role. A package the owner adds reaches everyone disabled, and each person enables their own copy.</p>
          </div>
          <span class="state-summary num">
            {extensions.length} {extensions.length === 1 ? "package" : "packages"}
            {#if !backend}
              <span class="preview-badge">Preview data</span>
            {/if}
          </span>
        </div>

        {#if loadState === "loading"}
          <p class="panel-note">Reading installed packages.</p>
        {:else if extensions.length === 0}
          <p class="panel-note">
            No extensions are installed. The built-in Public Domain sample is
            seeded when Marquee starts.
          </p>
        {:else}
          {#each extensions as extension (extension.id)}
            <article class="extension-card" aria-labelledby={`ext-${extension.id}`}>
              <div class="extension-top">
                <span class="extension-icon" aria-hidden="true">
                  <Icon name="layers" size={24} />
                </span>
                <div class="extension-copy">
                  <div class="extension-title-row">
                    <h3 id={`ext-${extension.id}`}>{extension.name}</h3>
                    <span class="trust-badge" class:builtin={extension.trust === "builtin"}>
                      {trustLabel(extension.trust)}
                    </span>
                    <span class="enabled-badge" class:on={extension.enabled}>
                      {extension.enabled ? "Enabled" : "Disabled"}
                    </span>
                    {#if extension.ownerManaged}
                      <span class="enabled-badge">Added by the server owner</span>
                    {/if}
                    {#if !backend && extension.trust !== "builtin"}
                      <span class="preview-badge">Preview data</span>
                    {/if}
                  </div>
                  <p class="extension-id">
                    <span>{extension.id}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span class="num">v{extension.version}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span>API {extension.apiVersion}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span>{sourceLabel(extension)}</span>
                  </p>
                  <p class="extension-description">{extension.description}</p>
                  <div class="chip-row">
                    <span class="chip">{pickerSourceLabel(extension)}</span>
                    {#each extension.capabilities as capability (capability)}
                      <span class="chip">{capabilityLabel(capability)}</span>
                    {/each}
                    <span class="chip legal">{legalLabel(extension.legalKind)}</span>
                    {#each pickerMarks(extension) as mark (mark)}
                      <span class="chip">{mark}</span>
                    {/each}
                  </div>
                  {#if extension.capabilities.includes("pstream")}
                    <p class="panel-note pstream-note num">
                      Pstream capability. Streams with custom headers need the loopback proxy. API {extension.apiVersion}.
                    </p>
                  {/if}
                </div>
              </div>

              <div class="fact-grid">
                <div class="fact">
                  <span>Trust</span>
                  <span>{trustLabel(extension.trust)}</span>
                </div>
                <div class="fact">
                  <span>Legal kind</span>
                  <span>{legalLabel(extension.legalKind)}</span>
                </div>
                <div class="fact">
                  <span>Storage</span>
                  <span class="num">{extension.storageKb} KB, encrypted server store</span>
                </div>
                <div class="fact">
                  <span>Code hash</span>
                  <span class="mono">{extension.codeSha256.slice(0, 16)}...</span>
                </div>
              </div>

              <div class="health-row" class:failed={extension.lastHealth && !extension.lastHealth.ok}>
                <span class="health-icon" aria-hidden="true">
                  <Icon
                    name={extension.lastHealth?.ok ? "check" : extension.lastHealth ? "alert" : "info"}
                    size={16}
                  />
                </span>
                <div class="health-copy">
                  <b>Last health</b>
                  <span>{healthLine(extension.lastHealth)}</span>
                  {#if extension.lastError}
                    <span class="health-error">{extension.lastError}</span>
                  {/if}
                </div>
              </div>

              <div class="extension-actions">
                <button
                  class="toggle-button"
                  type="button"
                  role="switch"
                  aria-checked={extension.enabled}
                  aria-label={`${extension.enabled ? "Disable" : "Enable"} ${extension.name}`}
                  onclick={() => void toggleExtension(extension)}
                  disabled={toggleBusy !== null}
                >
                  <span class="toggle-track" class:on={extension.enabled} aria-hidden="true">
                    <span class="toggle-thumb"></span>
                  </span>
                  <span>{extension.enabled ? "Enabled" : "Disabled"}</span>
                </button>
                <button
                  class="button-paper"
                  onclick={() => void checkHealth(extension)}
                  disabled={healthBusy !== null}
                >
                  <Icon name="refresh" size={15} />
                  {healthBusy === extension.id ? "Checking..." : "Health check"}
                </button>
                {#if hasCatalog(extension)}
                  <button
                    class="button-line"
                    onclick={() => void testCatalog(extension)}
                    disabled={catalogBusy !== null || !extension.enabled}
                  >
                    <Icon name="search" size={15} />
                    {catalogBusy === extension.id ? "Testing..." : "Test catalog"}
                  </button>
                {/if}
                <button class="text-button" onclick={() => void openLogs(extension)}>
                  <Icon name="chevron-right" size={14} />
                  Logs
                </button>
                {#if extension.trust !== "builtin" && !extension.ownerManaged}
                  {#if pendingRemoveId === extension.id}
                    <span class="confirm-note">Remove it for everyone, with all storage and logs?</span>
                    <button class="button-danger" onclick={() => void removeExtension(extension)}>
                      <Icon name="trash" size={14} />
                      Remove
                    </button>
                    <button class="text-button" onclick={() => (pendingRemoveId = null)}>
                      Cancel
                    </button>
                  {:else}
                    <button
                      class="text-button danger"
                      onclick={() => void removeExtension(extension)}
                    >
                      <Icon name="trash" size={14} />
                      Remove
                    </button>
                  {/if}
                {/if}
              </div>
            </article>
          {/each}
        {/if}

        {#if message}
          <p
            class="key-message"
            class:error={messageTone === "error"}
            class:success={messageTone === "success"}
            role="status"
          >
            {message}
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="stremio-title">
        <div class="panel-head">
          <div>
            <h2 id="stremio-title">Stremio addons</h2>
            <p>Stream and catalog addons by manifest URL. Catalog only addons never return streams. Disabled addons are never queried.</p>
          </div>
          <span class="state-summary num">
            {stremioAddons.length} {stremioAddons.length === 1 ? "addon" : "addons"}
            {#if !backend}
              <span class="preview-badge">Preview data</span>
            {/if}
          </span>
        </div>

        {#if !backend}
          <div class="page-notice">
            <DataNotice
              tone="info"
              title="Preview data"
              body="This browser preview shows one sample Stremio addon. Adding, health checks and removal run in the desktop app. Install stays disabled here, like the .mqx flow."
            />
          </div>
        {/if}

        <form
          class="stremio-form"
          onsubmit={(event) => {
            event.preventDefault();
            reviewStremioManifest();
          }}
        >
          <label class="stremio-label" for="stremio-manifest">
            Addon manifest URL
            <span class="stremio-hint">Paste the full https manifest link. No file paths.</span>
          </label>
          <div class="stremio-row">
            <input
              id="stremio-manifest"
              class="stremio-input"
              type="url"
              inputmode="url"
              autocomplete="off"
              spellcheck={false}
              placeholder="https://addons.example.com/manifest.json"
              bind:value={manifestUrl}
              aria-invalid={manifestError.length > 0}
              aria-describedby={manifestError ? "stremio-manifest-error" : undefined}
            />
            <button class="button-paper" type="submit" disabled={stremioInstallBusy}>
              <Icon name="plus" size={15} />
              Review permissions
            </button>
          </div>
          {#if manifestError}
            <p class="key-message error" id="stremio-manifest-error" role="alert">{manifestError}</p>
          {/if}
          {#if !backend}
            <p class="panel-note desktop-note">
              The desktop app fetches the manifest through Rust, checks https and the public host, and stores the addon only after you consent. Nothing is fetched here.
            </p>
          {/if}
        </form>

        {#if stremioState === "loading"}
          <p class="panel-note">Reading installed Stremio addons.</p>
        {:else if stremioState === "error"}
          <DataNotice
            title={stremioOffline ? "You are offline" : "Stremio addons could not load"}
            body={stremioError}
            actionLabel="Try again"
            onAction={() => void loadStremio()}
          />
        {:else if stremioAddons.length === 0}
          <p class="panel-note">
            No Stremio addons yet. Paste a public https manifest URL above. Private hosts, userinfo and non default ports are rejected.
          </p>
        {:else}
          {#each stremioAddons as addon (addon.id)}
            <article class="extension-card" aria-labelledby={`stremio-${addon.id}`}>
              <div class="extension-top">
                <span class="extension-icon" aria-hidden="true">
                  <Icon name="layers" size={24} />
                </span>
                <div class="extension-copy">
                  <div class="extension-title-row">
                    <h3 id={`stremio-${addon.id}`}>{addon.name}</h3>
                    <span class="trust-badge">Unsigned</span>
                    {#if isCatalogOnly(addon)}
                      <span class="enabled-badge">Catalog only</span>
                    {/if}
                    <span class="enabled-badge" class:on={addon.enabled}>
                      {addon.enabled ? "Enabled" : "Disabled"}
                    </span>
                    {#if !backend}
                      <span class="preview-badge">Preview data</span>
                    {/if}
                  </div>
                  <p class="extension-id">
                    <span>{addon.id}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span class="num">v{addon.version}</span>
                  </p>
                  {#if addon.manifestUrl}
                    <p class="extension-id">
                      <span class="mono">{addon.manifestUrl}</span>
                    </p>
                  {/if}
                  <div class="chip-row">
                    {#each addon.resources as resource (resource)}
                      <span class="chip">{resource}</span>
                    {/each}
                    {#each addon.types as type (type)}
                      <span class="chip">{type}</span>
                    {/each}
                    {#if addon.prefixes.length > 0}
                      <span class="chip legal">Prefixes {addon.prefixes.join(", ")}</span>
                    {:else}
                      <span class="chip legal">No id prefix limit</span>
                    {/if}
                  </div>
                  {#if isCatalogOnly(addon)}
                    <p class="panel-note desktop-note">
                      Catalog only. It never returns streams in detail.
                    </p>
                  {/if}
                </div>
              </div>

              <div class="health-row" class:failed={stremioHealth[addon.id] && !stremioHealth[addon.id]?.ok}>
                <span class="health-icon" aria-hidden="true">
                  <Icon
                    name={stremioHealth[addon.id]?.ok ? "check" : stremioHealth[addon.id] ? "alert" : "info"}
                    size={16}
                  />
                </span>
                <div class="health-copy">
                  <b>Last health</b>
                  <span>{stremioHealthLine(stremioHealth[addon.id])}</span>
                </div>
              </div>

              <div class="extension-actions">
                <button
                  class="toggle-button"
                  type="button"
                  role="switch"
                  aria-checked={addon.enabled}
                  aria-label={`${addon.enabled ? "Disable" : "Enable"} ${addon.name}`}
                  onclick={() => void toggleStremioAddon(addon)}
                  disabled={stremioToggleBusy !== null}
                >
                  <span class="toggle-track" class:on={addon.enabled} aria-hidden="true">
                    <span class="toggle-thumb"></span>
                  </span>
                  <span>{addon.enabled ? "Enabled" : "Disabled"}</span>
                </button>
                <button
                  class="button-paper"
                  onclick={() => void checkStremioHealth(addon)}
                  disabled={stremioHealthBusy !== null}
                >
                  <Icon name="refresh" size={15} />
                  {stremioHealthBusy === addon.id ? "Checking..." : "Health check"}
                </button>
                <button class="text-button" onclick={() => toggleStremioLog(addon.id)} aria-expanded={stremioLogOpen === addon.id}>
                  <Icon name="chevron-right" size={14} />
                  Logs
                </button>
                {#if stremioPendingRemove === addon.id}
                  <span class="confirm-note">Remove this addon?</span>
                  <button class="button-danger" onclick={() => void removeStremioAddon(addon)}>
                    <Icon name="trash" size={14} />
                    Remove
                  </button>
                  <button class="text-button" onclick={() => (stremioPendingRemove = null)}>
                    Cancel
                  </button>
                {:else}
                  <button
                    class="text-button danger"
                    onclick={() => void removeStremioAddon(addon)}
                  >
                    <Icon name="trash" size={14} />
                    Remove
                  </button>
                {/if}
              </div>

              {#if stremioLogOpen === addon.id}
                <div class="log-panel">
                  <div class="log-head">
                    <span>Local summary</span>
                  </div>
                  <div class="log-list" role="log" aria-label="Stremio addon summary">
                    <div class="log-line">
                      <span class="log-time num">Installed {formatHistoryWhen(addon.installedAt)}</span>
                      <span class="log-level">info</span>
                      <span class="log-message">
                        {#if addon.manifestUrl}Manifest {addon.manifestUrl} stored as {addon.id}.{:else}Stored as {addon.id}.{/if}
                      </span>
                    </div>
                    <div class="log-line">
                      <span class="log-time num">Updated {formatHistoryWhen(addon.updatedAt)}</span>
                      <span class="log-level">info</span>
                      <span class="log-message">Resources {addon.resources.join(", ")} with types {addon.types.join(", ") || "none"}.</span>
                    </div>
                    {#if stremioHealth[addon.id]}
                      <div class="log-line" class:error={!stremioHealth[addon.id]?.ok}>
                        <span class="log-time num">Checked {formatHistoryWhen(stremioHealth[addon.id]?.checkedAt ?? 0)}</span>
                        <span class="log-level">{stremioHealth[addon.id]?.ok ? "info" : "error"}</span>
                        <span class="log-message">{stremioHealth[addon.id]?.message}</span>
                      </div>
                    {/if}
                  </div>
                  <p class="panel-note desktop-note">
                    The full log ring stays in Rust. This slice shows install state and the last health result. Stream URLs are never stored.
                  </p>
                </div>
              {/if}
            </article>
          {/each}
        {/if}

        {#if stremioMessage}
          <p
            class="key-message"
            class:error={stremioTone === "error"}
            class:success={stremioTone === "success"}
            role="status"
          >
            {stremioMessage}
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="aether-title">
        <div class="panel-head">
          <div>
            <h2 id="aether-title">Aether packs</h2>
            <p>A small JSON source list by pack URL or file. Each entry becomes a disabled P-Stream package.</p>
          </div>
        </div>

        {#if !backend}
          <div class="page-notice">
            <DataNotice
              tone="info"
              title="Preview data"
              body="Aether pack import runs in the desktop app. This preview does not fetch pack URLs or write the SQLite store."
            />
          </div>
        {/if}

        <form
          class="stremio-form"
          onsubmit={(event) => {
            event.preventDefault();
            void importAetherPack();
          }}
        >
          <label class="stremio-label" for="aether-source">
            Pack URL
            <span class="stremio-hint">Paste the full https pack link. No bundled hosts.</span>
          </label>
          <div class="stremio-row">
            <input
              id="aether-source"
              class="stremio-input"
              type="url"
              inputmode="url"
              autocomplete="off"
              spellcheck={false}
              placeholder="https://packs.example.com/list.json"
              bind:value={aetherSource}
              aria-invalid={aetherError.length > 0}
              aria-describedby={aetherError ? "aether-source-error" : undefined}
            />
            <button class="button-paper" type="submit" disabled={aetherBusy}>
              <Icon name="plus" size={15} />
              {aetherBusy ? "Importing..." : "Import pack"}
            </button>
          </div>
          {#if aetherError}
            <p class="key-message error" id="aether-source-error" role="alert">{aetherError}</p>
          {/if}
          <p class="panel-note desktop-note">
            The server fetches the pack with a 10 second timeout and a 5 MB cap,
            rechecks redirects, validates each entry and stores community
            packages disabled by default. Paid and DRM hosts are rejected. Only
            the install owner can import.
          </p>
          <div class="upload-block">
            <label class="stremio-label" for="aether-upload">
              Or choose a pack JSON file
              <span class="stremio-hint">5 MB maximum. Read as bytes in the browser. No local path is sent.</span>
            </label>
            <input
              id="aether-upload"
              class="upload-input"
              type="file"
              accept=".json,application/json"
              aria-label="Choose an Aether pack JSON file to import"
              onchange={(event) => void importAetherFile(event)}
              disabled={aetherBusy || !backend}
            />
          </div>
        </form>

        {#if aetherMessage}
          <p
            class="key-message"
            class:error={aetherTone === "error"}
            class:success={aetherTone === "success"}
            role="status"
          >
            {aetherMessage}
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="fork-title">
        <div class="panel-head">
          <div>
            <h2 id="fork-title">Fork registries</h2>
            <p>A providers fork repo or npm package. Each usable entry becomes a disabled P-Stream package.</p>
          </div>
        </div>

        {#if !backend}
          <div class="page-notice">
            <DataNotice
              tone="info"
              title="Preview data"
              body="Fork registry import runs in the desktop app. This preview shows sample entries and writes nothing."
            />
          </div>
        {/if}

        <form
          class="stremio-form"
          onsubmit={(event) => {
            event.preventDefault();
            void previewForkRegistry();
          }}
        >
          <label class="stremio-label" for="fork-source">
            Registry URL
            <span class="stremio-hint">Paste a github.com repo or npm package link. Code is read as text and never run.</span>
          </label>
          <div class="stremio-row">
            <input
              id="fork-source"
              class="stremio-input"
              type="url"
              inputmode="url"
              autocomplete="off"
              spellcheck={false}
              placeholder="https://github.com/example/providers-fork"
              bind:value={forkSource}
              aria-invalid={forkError.length > 0}
              aria-describedby={forkError ? "fork-source-error" : undefined}
            />
            <button
              class="button-paper"
              type="submit"
              disabled={forkBusy || !desktop}
              title={!desktop
                ? "Fork registry preview is not implemented on the self-hosted server yet."
                : undefined}
            >
              <Icon name="search" size={15} />
              {forkBusy ? "Reading..." : "Preview registry"}
            </button>
          </div>
          {#if forkError}
            <p class="key-message error" id="fork-source-error" role="alert">{forkError}</p>
          {/if}
          {#if desktop}
            <p class="panel-note desktop-note">
              Rust fetches the all.ts registry file with a 10 second timeout and a 5 MB cap, rechecks redirects, reads sources and embeds as text without running them, and validates each entry. Maker blocks without code get generated bridge code when hosts exist. Missing hosts stay not installable. Paid, DRM, private and torrent hosts are rejected.
            </p>
          {:else}
            <p class="panel-note desktop-note">
              Fork registry preview and import are not implemented on the
              self-hosted server yet (HTTP 501). The form stays here so the
              planned shape is visible, and nothing is fetched or written.
            </p>
          {/if}
        </form>

        {#if forkPreview}
          <div class="page-notice">
            <DataNotice
              tone="warning"
              title="Third party explicit"
              body={`This registry lists ${forkPreview.sources.length} ${forkPreview.sources.length === 1 ? "entry" : "entries"}. Entries install disabled and stay inert until you enable one. Enable only hosts you trust.`}
            />
          </div>
          <p class="panel-note num">
            {forkPreview.registry} at v{forkPreview.version}. Dropped {forkPreview.dropped} bad {forkPreview.dropped === 1 ? "entry" : "entries"}.
          </p>
          {#each forkPreview.sources as entry (entry.id)}
            <article class="extension-card" aria-labelledby={`fork-${entry.id}`}>
              <div class="extension-top">
                <span class="extension-icon" aria-hidden="true">
                  <Icon name="layers" size={24} />
                </span>
                <div class="extension-copy">
                  <div class="extension-title-row">
                    <h3 id={`fork-${entry.id}`}>{entry.name}</h3>
                    <span class="chip">{entry.kind === "embed" ? "Embed" : "Source"}</span>
                    <span class="enabled-badge" class:on={entry.installable}>
                      {entry.installable ? "Installs disabled" : "Skipped"}
                    </span>
                  </div>
                  <p class="extension-id">
                    <span class="mono">{entry.id}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span class="num">v{entry.version}</span>
                  </p>
                  <div class="chip-row">
                    {#each aetherMarks(entry.meta) as mark (mark)}
                      <span class="chip">{mark}</span>
                    {/each}
                    {#if entry.installable && entry.generated}
                      <span class="chip">Generated bridge</span>
                    {/if}
                    {#if !entry.installable}
                      <span class="chip legal">Needs review</span>
                    {/if}
                    {#if entry.note}
                      <span class="chip legal">{entry.note}</span>
                    {/if}
                  </div>
                  {#if entry.hosts.length > 0}
                    <p class="panel-note num">Hosts: {entry.hosts.join(", ")}</p>
                  {/if}
                </div>
              </div>
            </article>
          {/each}
          {#if forkPreview.warnings.length > 0}
            <p class="panel-note warning-note">
              {forkPreview.warnings.slice(0, 2).join(" ")}
            </p>
          {/if}
          <label class="stremio-label" for="fork-consent">
            <input
              id="fork-consent"
              type="checkbox"
              bind:checked={forkConsent}
            />
            I understand these are third party sources with generated bridge code. Install disabled only. I will review hosts before enabling.
          </label>
          <button
            class="button-paper"
            type="button"
            onclick={() => void importForkRegistry()}
            disabled={!backend || forkBusy || !forkConsent || !forkPreview.sources.some((entry) => entry.installable) || !desktop}
            title={!desktop
              ? "Fork registry import is not implemented on the self-hosted server yet."
              : undefined}
          >
            <Icon name="plus" size={15} />
            {forkBusy ? "Importing..." : "Import disabled"}
          </button>
          {#if !backend}
            <p class="panel-note desktop-note">
              Import writes to the SQLite store, so it stays disabled in this preview.
            </p>
          {/if}
        {/if}

        {#if forkMessage}
          <p
            class="key-message"
            class:error={forkTone === "error"}
            class:success={forkTone === "success"}
            role="status"
          >
            {forkMessage}
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="cloudstream-title">
        <div class="panel-head">
          <div>
            <h2 id="cloudstream-title">CloudStream lists</h2>
            <p>A plugins.json list of CloudStream CS3 plugins. Jars never run. Each legal row becomes a disabled package.</p>
          </div>
        </div>

        {#if !backend}
          <div class="page-notice">
            <DataNotice
              tone="info"
              title="Preview data"
              body="CloudStream import runs in the desktop app. This preview lists sample rows and writes nothing."
            />
          </div>
        {/if}

        <form
          class="stremio-form"
          onsubmit={(event) => {
            event.preventDefault();
            void previewCloudstreamList();
          }}
        >
          <label class="stremio-label" for="cloudstream-source">
            Plugins list URL
            <span class="stremio-hint">Paste the full https plugins.json link. No .cs3 or .jar file is fetched or run.</span>
          </label>
          <div class="stremio-row">
            <input
              id="cloudstream-source"
              class="stremio-input"
              type="url"
              inputmode="url"
              autocomplete="off"
              spellcheck={false}
              placeholder="https://.../plugins.json"
              bind:value={cloudSource}
              aria-invalid={cloudError.length > 0}
              aria-describedby={cloudError ? "cloudstream-source-error" : undefined}
            />
            <button
              class="button-paper"
              type="submit"
              disabled={cloudBusy || !desktop}
              title={!desktop
                ? "CloudStream preview is not implemented on the self-hosted server yet."
                : undefined}
            >
              <Icon name="search" size={15} />
              {cloudBusy ? "Reading..." : "Preview list"}
            </button>
          </div>
          {#if cloudError}
            <p class="key-message error" id="cloudstream-source-error" role="alert">{cloudError}</p>
          {/if}
          {#if desktop}
            <p class="panel-note desktop-note">
              Rust fetches the list with a 10 second timeout and a 5 MB cap, rechecks redirects, validates name, a .cs3 url, version and status 1, and maps legal rows to disabled packages. Installer rows map to guidance only. Paid, DRM and private rows are rejected.
            </p>
          {:else}
            <p class="panel-note desktop-note">
              CloudStream preview and import are not implemented on the
              self-hosted server yet (HTTP 501). The form stays here so the
              planned shape is visible, and nothing is fetched or written.
            </p>
          {/if}
        </form>

        {#if cloudPreview}
          <div class="page-notice">
            <DataNotice
              tone="warning"
              title="Third party explicit"
              body={`This list holds ${cloudPreview.entries.length} ${cloudPreview.entries.length === 1 ? "row" : "rows"}. Rows install disabled and stay inert until you enable one. Enable only hosts you trust. CS3 jars never run.`}
            />
          </div>
          <p class="panel-note num">
            {cloudPreview.registry} at v{cloudPreview.version}. Dropped {cloudPreview.dropped} bad {cloudPreview.dropped === 1 ? "row" : "rows"}.
          </p>
          {#each cloudPreview.entries as entry (entry.id)}
            <article class="extension-card" aria-labelledby={`cloudstream-${entry.id}`}>
              <div class="extension-top">
                <span class="extension-icon" aria-hidden="true">
                  <Icon name="layers" size={24} />
                </span>
                <div class="extension-copy">
                  <div class="extension-title-row">
                    <h3 id={`cloudstream-${entry.id}`}>{entry.name}</h3>
                    <span class="chip">{cloudstreamKindLabel(entry.kind)}</span>
                    <span class="enabled-badge" class:on={entry.installable}>
                      {entry.installable ? "Installs disabled" : "Skipped"}
                    </span>
                  </div>
                  <p class="extension-id">
                    <span class="mono">{entry.id}</span>
                    <span class="dot" aria-hidden="true">·</span>
                    <span class="num">v{entry.version}</span>
                  </p>
                  <div class="chip-row">
                    <span class="chip legal">{legalLabel(entry.legalKind)}</span>
                    {#if entry.installable && entry.generated}
                      <span class="chip">Generated bridge</span>
                    {/if}
                    {#if !entry.installable}
                      <span class="chip legal">Guidance only</span>
                    {/if}
                    {#if entry.note}
                      <span class="chip legal">{entry.note}</span>
                    {/if}
                  </div>
                  {#if entry.hosts.length > 0}
                    <p class="panel-note num">Hosts: {entry.hosts.join(", ")}</p>
                  {/if}
                </div>
              </div>
            </article>
          {/each}
          {#if cloudPreview.warnings.length > 0}
            <p class="panel-note warning-note">
              {cloudPreview.warnings.slice(0, 2).join(" ")}
            </p>
          {/if}
          <label class="stremio-label" for="cloudstream-consent">
            <input
              id="cloudstream-consent"
              type="checkbox"
              bind:checked={cloudConsent}
            />
            I understand these map to third party bridge code and CS3 jars never run. Import installs disabled packages only. I will review hosts before enabling.
          </label>
          <button
            class="button-paper"
            type="button"
            onclick={() => void importCloudstreamList()}
            disabled={!backend || cloudBusy || !cloudConsent || !cloudPreview.entries.some((entry) => entry.installable) || !desktop}
            title={!desktop
              ? "CloudStream import is not implemented on the self-hosted server yet."
              : undefined}
          >
            <Icon name="plus" size={15} />
            {cloudBusy ? "Importing..." : "Import disabled"}
          </button>
          {#if !backend}
            <p class="panel-note desktop-note">
              Import writes to the SQLite store, so it stays disabled in this preview.
            </p>
          {/if}
        {/if}

        {#if cloudMessage}
          <p
            class="key-message"
            class:error={cloudTone === "error"}
            class:success={cloudTone === "success"}
            role="status"
          >
            {cloudMessage}
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="catalog-title">
        <div class="panel-head">
          <div>
            <h2 id="catalog-title">Test catalog</h2>
            <p>Runs <code>catalog.list</code> through the host and validates every row.</p>
          </div>
          {#if catalog}
            <span class="state-summary num">
              {catalog.items.length} items · {catalog.dropped} dropped
            </span>
          {/if}
        </div>

        {#if !catalog}
          <p class="panel-note">
            No result yet. Choose Test catalog on an enabled package. The
            built-in sample needs no network request and returns three verified
            legal items.
          </p>
        {:else if catalog.items.length === 0}
          <p class="panel-note">
            The catalog test returned no valid rows. Check the log panel for the
            reason each row was dropped.
          </p>
        {:else}
          {#if catalogExtension}
            <p class="catalog-source-line">
              Result from <b>{catalogExtension.name}</b>, trust {trustLabel(catalogExtension.trust)}.
            </p>
          {/if}
          <div class="catalog-grid">
            {#each catalog.items as item (item.id)}
              <article class="catalog-card">
                <div class="catalog-art">
                  <Artwork
                    src={item.artworkUrl ?? ""}
                    alt=""
                    title={item.title}
                    accent="#3a2b14"
                    showFallbackTitle={false}
                  />
                  <span class="catalog-mark">{legalLabel(catalogExtension?.legalKind ?? "unknown")}</span>
                </div>
                <div class="catalog-copy">
                  <span class="catalog-kind">{itemKind(item)}</span>
                  <h3>{item.title}</h3>
                  <p class="catalog-meta num">
                    {itemYear(item)} · {itemRuntime(item)}
                  </p>
                  <p class="catalog-license">{item.licenseLabel}</p>
                  <p class="catalog-source">{hostOf(item.sourcePage)}</p>
                </div>
              </article>
            {/each}
          </div>
          {#if catalog.dropped > 0}
            <p class="panel-note warning-note">
              {catalog.dropped} bad {catalog.dropped === 1 ? "row was" : "rows were"} dropped
              with a log line. The host did not crash.
            </p>
          {/if}
        {/if}
      </section>
    </div>

    <aside class="extensions-side">
      <section class="panel" aria-labelledby="logs-title">
        <div class="panel-head">
          <div>
            <h2 id="logs-title">Logs</h2>
            <p>
              {logTarget ? logTarget.name : "No package selected"}. A compact
              local ring, 500 lines maximum.
            </p>
          </div>
          <button
            class="text-button"
            aria-expanded={logsOpen}
            aria-controls="extension-logs"
            onclick={() => void toggleLogs()}
            disabled={!logTarget}
          >
            <Icon name="chevron-right" size={14} />
            <span>{logsOpen ? "Hide" : `Open${logCount > 0 ? ` (${logCount})` : ""}`}</span>
          </button>
        </div>
        {#if logsOpen}
          <div class="log-panel" id="extension-logs">
            <div class="log-head">
              <span>Newest first</span>
              <button
                class="text-button"
                onclick={() => logTarget && void loadLogs(logTarget.id, true)}
                disabled={logsBusy || !logTarget}
              >
                {logsBusy ? "Refreshing..." : "Refresh"}
              </button>
            </div>
            {#if logsError}
              <p class="log-error">{logsError}</p>
            {:else if logs.length === 0}
              <p class="log-empty">No log lines yet. Run a check or the catalog test.</p>
            {:else}
              <div class="log-list" role="log" aria-label="Extension logs">
                {#each logs as entry (entry.id)}
                  <div class="log-line" class:error={entry.level === "error"} class:warn={entry.level === "warn"}>
                    <span class="log-time num">{formatHistoryWhen(entry.createdAt)}</span>
                    <span class="log-level">{entry.level}</span>
                    <span class="log-message">{entry.message}</span>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {:else}
          <p class="panel-note">
            Open the log ring after a health check or catalog test. Entries are
            local, capped and redacted before storage.
          </p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="install-title">
        <div class="panel-head">
          <div>
            <h2 id="install-title">Install a package</h2>
            <p>One .mqx file, inspected before anything is stored.</p>
          </div>
          <span class="next-badge" class:ready={backend}>{backend ? "Owner only" : "Preview"}</span>
        </div>
        <label class="upload-field" for="mqx-upload">
          <span class="upload-title">Choose a .mqx package</span>
          <span class="upload-hint">4 MB maximum. Read as bytes in the browser. No local path is sent.</span>
        </label>
        <input
          id="mqx-upload"
          class="upload-input"
          type="file"
          accept=".mqx"
          aria-label="Choose a .mqx package to inspect"
          onchange={(event) => void inspectPackage(event)}
          disabled={inspectBusy}
        />
        {#if inspectBusy}
          <p class="panel-note" role="status">Inspecting the package.</p>
        {/if}
        <p class="panel-note">
          The server inspects the bytes in memory, validates the manifest and
          legal kind, and shows a permission sheet. Install happens only after you
          consent, and only the install owner can finish it. A built-in id cannot
          be replaced.
        </p>
        {#if !backend}
          <button class="button-line preview-sheet-button" onclick={openPreviewSheet}>
            <Icon name="info" size={15} />
            Preview the permission sheet
          </button>
        {/if}
        {#if installError}
          <p class="key-message error" role="alert">{installError}</p>
        {/if}
      </section>

      <section class="panel" aria-labelledby="limits-title">
        <div class="panel-head">
          <div>
            <h2 id="limits-title">Host limits</h2>
            <p>The sandbox is enforced in Rust, not by the manifest.</p>
          </div>
        </div>
        <div class="fact"><span>Deadline</span><span>8 s / 15 s for stream and pstream</span></div>
        <div class="fact"><span>Memory</span><span class="num">64 MB</span></div>
        <div class="fact"><span>Stack</span><span class="num">1 MB</span></div>
        <div class="fact"><span>Isolation</span><span>Fresh runtime per call</span></div>
        <div class="fact"><span>Network</span><span>Declared origins only</span></div>
        <div class="fact"><span>Storage</span><span>Encrypted server store, 1 MB maximum</span></div>
      </section>

      <section class="panel" aria-labelledby="legal-title">
        <div class="panel-head">
          <div>
            <h2 id="legal-title">Legal boundary</h2>
            <p>No extension can turn Marquee into a paid-stream player.</p>
          </div>
        </div>
        <p class="panel-note">
          Only catalog, metadata, availability, stream and pstream operations
          exist. A stream must be an allowlisted HTTPS media URL with a license
          label. Pstream streams with custom headers need the loopback proxy.
          There is no DRM, paid-service stream, torrent, filesystem, process,
          environment or ambient network access.
        </p>
      </section>
    </aside>
  </div>
</div>

{#if inspection}
  <PermissionSheet
    {inspection}
    preview={sheetPreview}
    installing={installBusy}
    error={installError}
    onInstall={() => void installPackage()}
    onClose={closeSheet}
  />
{/if}

{#if stremioSheetUrl}
  <StremioPermissionSheet
    manifestUrl={stremioSheetUrl}
    host={stremioSheetHost}
    preview={stremioSheetPreview || !backend}
    installing={stremioInstallBusy}
    error={stremioInstallError}
    onInstall={() => void installStremioAddon()}
    onClose={closeStremioSheet}
  />
{/if}

<style>
  .extensions-head {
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

  .page-notice {
    margin-bottom: 16px;
  }

  .extensions-layout {
    display: flex;
    gap: 28px;
    align-items: flex-start;
  }

  .extensions-main {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: 16px;
    max-width: 880px;
    min-width: 0;
  }

  .extensions-side {
    display: flex;
    flex: none;
    flex-direction: column;
    gap: 16px;
    width: 330px;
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

  .panel-head code {
    padding: 1px 4px;
    border-radius: 4px;
    background: var(--code-background, rgb(247 239 227 / 0.06));
    color: var(--ink-2);
    font-family: var(--font-mono, "Cascadia Mono", Consolas, monospace);
    font-size: 12px;
  }

  .state-summary {
    display: inline-flex;
    flex: none;
    align-items: center;
    gap: 8px;
    color: var(--muted);
    font-size: 13px;
    text-align: right;
  }

  .preview-badge {
    padding: 2px 7px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    color: var(--ink-2);
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    white-space: nowrap;
  }

  .panel-note {
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .desktop-note {
    margin-top: 10px;
  }

  .pstream-note {
    margin-top: 8px;
  }

  .extension-card {
    padding: 16px;
    border: 1px solid var(--line-strong);
    border-radius: 12px;
    background: var(--bg-2);
  }

  .extension-card + .extension-card {
    margin-top: 12px;
  }

  .extension-top {
    display: flex;
    gap: 14px;
    align-items: flex-start;
  }

  .extension-icon {
    display: grid;
    flex: none;
    place-items: center;
    width: 54px;
    height: 54px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    background: linear-gradient(145deg, rgb(245 165 36 / 0.18), rgb(23 18 9 / 0.9));
    color: var(--champagne);
  }

  .extension-copy {
    min-width: 0;
    flex: 1;
  }

  .extension-title-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }

  .extension-title-row h3 {
    font-family: var(--font-display);
    font-size: 24px;
    font-weight: 600;
    line-height: 1.1;
  }

  .trust-badge,
  .enabled-badge,
  .next-badge {
    padding: 2px 7px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    color: var(--ink-2);
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    white-space: nowrap;
  }

  .trust-badge.builtin {
    border-color: rgb(232 196 122 / 0.5);
    color: var(--champagne);
  }

  .trust-badge:not(.builtin) {
    border-color: rgb(214 161 90 / 0.5);
    color: #d6a15a;
  }

  .enabled-badge {
    color: var(--muted);
  }

  .enabled-badge.on {
    color: #b7d6a8;
  }

  .extension-id {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    margin-top: 4px;
    color: var(--muted);
    font-size: 12px;
  }

  .extension-description {
    max-width: 640px;
    margin-top: 7px;
    color: var(--ink-2);
    font-size: 13px;
    line-height: 1.5;
  }

  .chip-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 10px;
  }

  .chip {
    padding: 2px 8px;
    border: 1px solid var(--line);
    border-radius: 20px;
    color: var(--ink-2);
    font-size: 11px;
    font-weight: 500;
  }

  .chip.legal {
    border-color: rgb(232 196 122 / 0.35);
    color: var(--champagne);
  }

  .fact-grid {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 1px;
    margin-top: 14px;
    overflow: hidden;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--line);
  }

  .fact-grid .fact {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 9px 10px;
    background: var(--bg);
    font-size: 12px;
  }

  .fact-grid .fact span:first-child {
    color: var(--muted);
    font-size: 11px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }

  .mono {
    font-family: var(--font-mono, "Cascadia Mono", Consolas, monospace);
    font-size: 11px;
  }

  .health-row {
    display: flex;
    gap: 10px;
    align-items: flex-start;
    margin-top: 12px;
    padding: 10px 12px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--panel);
  }

  .health-icon {
    display: grid;
    flex: none;
    place-items: center;
    width: 24px;
    height: 24px;
    border-radius: 50%;
    color: var(--ink-2);
  }

  .health-row:not(.failed) .health-icon {
    color: #b7d6a8;
  }

  .health-row.failed .health-icon {
    color: #e7a08b;
  }

  .health-copy {
    display: flex;
    flex-direction: column;
    gap: 1px;
    min-width: 0;
    font-size: 13px;
  }

  .health-copy b {
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: var(--muted);
  }

  .health-copy span {
    color: var(--ink-2);
    line-height: 1.45;
  }

  .health-copy .health-error {
    color: #e7a08b;
  }

  .extension-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 14px;
    margin-top: 14px;
  }

  .extension-actions .button-paper {
    min-height: 38px;
    padding: 8px 16px;
    border-radius: 10px;
    font-size: 13px;
  }

  .extension-actions button:disabled {
    opacity: 0.5;
    cursor: default;
    transform: none;
  }

  .toggle-button {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    min-height: 38px;
    padding: 6px 12px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    color: var(--ink-2);
    font-size: 13px;
    font-weight: 500;
  }

  .toggle-button:hover:not(:disabled) {
    border-color: var(--ink-2);
    color: var(--ink);
  }

  .toggle-track {
    position: relative;
    width: 30px;
    height: 17px;
    border: 1px solid var(--line-strong);
    border-radius: 20px;
    background: rgb(247 239 227 / 0.08);
    transition: background 150ms ease;
  }

  .toggle-track.on {
    border-color: rgb(183 214 168 / 0.65);
    background: rgb(183 214 168 / 0.22);
  }

  .toggle-thumb {
    position: absolute;
    top: 2px;
    left: 2px;
    width: 11px;
    height: 11px;
    border-radius: 50%;
    background: var(--ink-2);
    transition: transform 150ms ease, background 150ms ease;
  }

  .toggle-track.on .toggle-thumb {
    background: #b7d6a8;
    transform: translateX(13px);
  }

  .confirm-note {
    color: #e7a08b;
    font-size: 12px;
  }

  .button-danger {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-height: 34px;
    padding: 6px 12px;
    border: 1px solid rgb(231 160 139 / 0.45);
    border-radius: 10px;
    color: #e7a08b;
    font-size: 12px;
    font-weight: 600;
  }

  .button-danger:hover {
    border-color: #e7a08b;
  }

  .text-button {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--muted);
    font-size: 13px;
    font-weight: 500;
  }

  .text-button:hover:not(:disabled) {
    color: var(--ink);
  }

  .text-button.danger {
    color: #e7a08b;
  }

  .log-panel {
    margin-top: 4px;
  }

  .log-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    color: var(--muted);
    font-size: 12px;
  }

  .log-list {
    display: flex;
    flex-direction: column;
    gap: 1px;
    max-height: 250px;
    margin-top: 8px;
    overflow-y: auto;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg);
  }

  .log-line {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 2px 8px;
    padding: 7px 9px;
    border-bottom: 1px solid var(--line);
    font-size: 11px;
  }

  .log-line:last-child {
    border-bottom: 0;
  }

  .log-time {
    overflow: hidden;
    color: var(--muted);
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .log-level {
    color: var(--ink-2);
    font-size: 9px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }

  .log-message {
    grid-column: 1 / -1;
  }

  .log-line.warn .log-level {
    color: #d6a15a;
  }

  .log-line.error .log-level {
    color: #e7a08b;
  }

  .log-message {
    color: var(--ink-2);
    overflow-wrap: anywhere;
  }

  .log-error,
  .log-empty {
    margin-top: 8px;
    color: var(--muted);
    font-size: 12px;
  }

  .log-error {
    color: #e7a08b;
  }

  .catalog-source-line {
    margin-bottom: 9px;
    color: var(--muted);
    font-size: 12px;
  }

  .catalog-source-line b {
    color: var(--ink-2);
    font-weight: 600;
  }

  .catalog-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 12px;
  }

  .catalog-card {
    overflow: hidden;
    border: 1px solid var(--line);
    border-radius: var(--radius-art);
    background: var(--bg-2);
  }

  .catalog-art {
    position: relative;
    aspect-ratio: 16 / 9;
    overflow: hidden;
    border-radius: var(--radius-art) var(--radius-art) 0 0;
    background: linear-gradient(135deg, #3a2b14, #1e1710);
  }

  .catalog-mark {
    position: absolute;
    top: 8px;
    left: 8px;
    padding: 3px 7px;
    border: 1px solid rgb(232 196 122 / 0.5);
    border-radius: 20px;
    background: rgb(8 5 2 / 0.74);
    color: var(--champagne);
    font-size: 9px;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .catalog-copy {
    padding: 11px 12px 13px;
  }

  .catalog-kind {
    color: var(--muted);
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.1em;
    text-transform: uppercase;
  }

  .catalog-copy h3 {
    margin-top: 2px;
    overflow: hidden;
    color: var(--ink);
    font-size: 15px;
    font-weight: 600;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .catalog-meta,
  .catalog-source {
    margin-top: 2px;
    overflow: hidden;
    color: var(--muted);
    font-size: 12px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .catalog-license {
    margin-top: 7px;
    color: var(--ink-2);
    font-size: 12px;
    line-height: 1.4;
  }

  .catalog-source {
    margin-top: 5px;
  }

  .key-message {
    margin-top: 12px;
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

  .warning-note {
    margin-top: 10px;
    color: #d6a15a;
  }

  .preview-sheet-button {
    width: 100%;
    min-height: 38px;
    margin-top: 10px;
    border-radius: 10px;
    font-size: 13px;
  }

  .next-badge {
    color: var(--muted);
  }

  .next-badge.ready {
    color: #b7d6a8;
    border-color: rgb(183 214 168 / 0.4);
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

  .stremio-form {
    margin-bottom: 16px;
    padding: 14px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--bg);
  }

  .stremio-label {
    display: block;
    color: var(--ink-2);
    font-size: 13px;
    font-weight: 600;
  }

  .stremio-hint {
    display: block;
    margin-top: 2px;
    color: var(--muted);
    font-size: 12px;
    font-weight: 400;
  }

  .stremio-row {
    display: flex;
    gap: 10px;
    margin-top: 10px;
  }

  .stremio-input {
    flex: 1;
    min-width: 0;
    min-height: 40px;
    padding: 8px 12px;
    border: 1px solid var(--line-strong);
    border-radius: 10px;
    background: var(--panel);
    color: var(--ink);
    font-size: 13px;
  }

  .stremio-input:focus-visible {
    outline: 2px solid var(--ember);
    outline-offset: 2px;
  }

  .stremio-row .button-paper {
    flex: none;
    min-height: 40px;
  }

  .upload-field {
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin-bottom: 8px;
    color: var(--ink-2);
    font-size: 13px;
    font-weight: 600;
  }

  .upload-hint {
    color: var(--muted);
    font-size: 12px;
    font-weight: 400;
    line-height: 1.45;
  }

  .upload-input {
    display: block;
    width: 100%;
    min-height: 38px;
    padding: 7px 10px;
    border: 1px dashed var(--line-strong);
    border-radius: 10px;
    background: var(--bg);
    color: var(--ink-2);
    font-size: 12px;
  }

  .upload-input:focus-visible {
    outline: 2px solid var(--ember);
    outline-offset: 2px;
  }

  .upload-input:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .upload-input::file-selector-button {
    margin-right: 10px;
    padding: 5px 10px;
    border: 1px solid var(--line-strong);
    border-radius: 8px;
    background: var(--panel);
    color: var(--ink);
    font: inherit;
    font-weight: 600;
    cursor: pointer;
  }

  .upload-block {
    margin-top: 12px;
  }

  @media (max-width: 1220px) {
    .extensions-layout {
      flex-direction: column;
    }

    .extensions-main {
      max-width: none;
      width: 100%;
    }

    .extensions-side {
      position: static;
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      width: 100%;
    }
  }

  @media (max-width: 860px) {
    .catalog-grid,
    .extensions-side,
    .fact-grid {
      grid-template-columns: 1fr;
    }

    .stremio-row {
      flex-direction: column;
    }

    .stremio-row .button-paper {
      width: 100%;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .toggle-track,
    .toggle-thumb,
    .extension-actions button {
      transition: none;
    }
  }
</style>
