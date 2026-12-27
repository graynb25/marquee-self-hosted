import jellyfinLogo from "../assets/providers/jellyfin.svg";
import plexLogo from "../assets/providers/plex.svg";
import {
  breakingBadEpisodes,
  demoProfile,
  episodeKey,
  providers as demoProviders,
  providerById,
  resumeSeeds,
  titleById,
  titles,
  topTenIds,
  trendingIds,
  upNextSeeds,
} from "./data/demo";
import { genreLabel, kindForScope, type BrowseScope, type BrowseSort } from "./browse";
import { backdropUrl, posterUrl, providerLogoUrl } from "./data/tmdb";
import { hasBackend, invokeCommand, isWebBackend } from "./ipc";
import { jellyfinWebItemUrl, parseJellyfinItemId } from "./jellyfin";
import { parsePlexItemId, plexWebItemUrl } from "./plex";
import {
  builtinPlaybackPlan,
  isBuiltinPlayableTitle,
  isCataloguePlayableTitle,
  PLAYBACK_FILM_ID,
} from "./player/sources";
import type { AppInfo as ShellAppInfo } from "./ipc";
import type {
  Availability,
  AvailabilityType,
  HistoryEntry as DemoHistoryEntry,
  MediaKind,
  Provider,
  ProviderId,
  Title,
} from "./types";

export type ApiErrorCode =
  | "NETWORK_OFFLINE"
  | "NETWORK_TIMEOUT"
  | "NETWORK_ERROR"
  | "TMDB_401"
  | "TMDB_429"
  | "TMDB_ERROR"
  | "NO_TMDB_KEY"
  | "KEYRING_UNAVAILABLE"
  | "DB_BUSY"
  | "DB_CORRUPT"
  | "DB_ERROR"
  | "NOT_FOUND"
  | "OFFER_URL_REJECTED"
  | "OFFER_UNAVAILABLE"
  | "OPENER_ERROR"
  | "PLAYBACK_REJECTED"
  | "MEDIA_PLAYBACK_REJECTED"
  | "MEDIA_PLAYBACK_FAILED"
  | "MEDIA_PLAYBACK_PROXY"
  | "JELLYFIN_TRANSCODE_REQUIRED"
  | "PLEX_TRANSCODE_REQUIRED"
  | "PLEX_TRANSCODE_FAILED"
  | "MEDIA_SERVER_UNREACHABLE"
  | "MEDIA_SERVER_AUTH"
  | "MEDIA_SERVER_INVALID"
  | "MEDIA_SERVER_DENIED"
  | "EXT_TIMEOUT"
  | "EXT_OOM"
  | "EXT_DENIED"
  | "EXT_INVALID"
  | "EXT_DISABLED"
  | "EXT_UNTRUSTED"
  | "EXT_PENDING_EXPIRED"
  | "EXT_ALREADY_BUILTIN"
  | "EXT_PACKAGE_INVALID"
  | "EXT_CONSENT_REQUIRED"
  | "FORK_NO_SOURCE_LIST"
  | "NATIVE_UNAVAILABLE"
  | "NATIVE_SESSION_UNKNOWN"
  | "NATIVE_LOAD_FAILED"
  | "NATIVE_COMMAND_REJECTED"
  | "VALIDATION"
  | "INTERNAL"
  | "NOT_IMPLEMENTED"
  | "UNAUTHORIZED";

export interface ApiErrorEnvelope {
  code: ApiErrorCode;
  message: string;
  diagnosticsId: string;
  retryAfterSec?: number;
  externalUrl?: string;
}

export type UpdateProbeError =
  | "timeout"
  | "connect"
  | "redirect"
  | "body"
  | "request";

export interface UpdateFeedProbe {
  endpointHost: string;
  finalHost: string | null;
  status: number | null;
  retryAfterSec: number | null;
  contentType: string | null;
  bodyBytes: number;
  bodySha256: string | null;
  bodyTruncated: boolean;
  elapsedMs: number;
  error: UpdateProbeError | null;
}

export class ApiCallError extends Error {
  readonly code: ApiErrorCode;
  readonly diagnosticsId: string;
  readonly retryAfterSec: number | undefined;
  readonly externalUrl: string | undefined;

  constructor(envelope: ApiErrorEnvelope) {
    super(envelope.message);
    this.name = "ApiCallError";
    this.code = envelope.code;
    this.diagnosticsId = envelope.diagnosticsId;
    this.retryAfterSec = envelope.retryAfterSec;
    this.externalUrl = envelope.externalUrl;
  }
}

export interface AppInfo extends ShellAppInfo {
  schemaVersion: number;
  tmdbKeyPresent: boolean;
}

export type LibraryStatus = "planned" | "watching" | "paused" | "completed" | "dropped";
export type Monetization = "flatrate" | "free" | "ads" | "rent" | "buy" | "addon";

export interface ProgressSummary {
  episodeId: string | null;
  season: number | null;
  episode: number | null;
  positionSec: number;
  durationSec: number;
  percent: number;
  updatedAt: number;
}

export interface ApiAvailability {
  providerId: string;
  type: AvailabilityType;
}

export interface ApiTitleSummary extends Omit<Title, "providers" | "availability"> {
  providers: string[];
  availability: ApiAvailability[];
  inLibrary: boolean;
  progress?: ProgressSummary;
}

export interface ApiProvider {
  id: string;
  tmdbProviderId: number | null;
  name: string;
  slug: string;
  logoPath: string | null;
  logoUrl?: string;
  displayPriority: number;
  kind: string;
  local: boolean;
  enabled: boolean;
}

export interface ApiPrice {
  amountCents: number;
  currency: string;
}

export interface ApiOffer {
  id: string;
  region: string;
  provider: ApiProvider;
  monetization: Monetization;
  quality: string | null;
  price: ApiPrice | null;
  deepLink: string | null;
  source: string;
  confidence: number;
  observedAt: number;
  expiresAt: number | null;
}

export interface ApiSeasonSummary {
  seasonNumber: number;
  name: string;
  overview: string;
  posterPath: string | null;
  airDate: string | null;
  episodeCount: number;
}

export interface ApiEpisode {
  id: string;
  titleId: string;
  season: number;
  number: number;
  name: string;
  overview: string;
  stillPath: string | null;
  airDate: string | null;
  runtimeMin: number | null;
  special: boolean;
  watched: boolean;
  progress?: ProgressSummary;
}

export interface ApiSeasonDetail {
  titleId: string;
  seasonNumber: number;
  name: string;
  overview: string;
  posterPath: string | null;
  airDate: string | null;
  episodes: ApiEpisode[];
  stale: boolean;
}

export interface ApiCredit {
  id: string;
  name: string;
  role: string;
  character: string | null;
  profilePath: string | null;
}

export interface ApiVideo {
  id: string;
  name: string;
  key: string;
  site: string;
  type: string;
  official: boolean;
}

export interface ApiExternalId {
  source: string;
  id: string;
  primary: boolean;
}

export interface ApiNextUp {
  episodeId: string;
  season: number;
  episode: number;
  name: string;
  stillPath: string | null;
  airDate: string | null;
}

export interface ApiLibraryEntry {
  titleId: string;
  status: LibraryStatus;
  rating: number | null;
  favorite: boolean;
  notes: string | null;
  addedAt: number;
  updatedAt: number;
  lastActivityAt: number | null;
  title?: ApiTitleSummary;
  progress?: ProgressSummary;
}

export interface ApiHistoryEntry {
  id: string;
  titleId: string;
  episodeId: string | null;
  title: ApiTitleSummary;
  episode: {
    id: string;
    season: number;
    number: number;
    name: string;
  } | null;
  watchedAt: number;
  positionSec: number;
  durationSec: number;
  completed: boolean;
  origin: string;
}

export interface ApiTitleDetail extends ApiTitleSummary {
  originalTitle: string | null;
  tagline: string | null;
  seasons: ApiSeasonSummary[];
  credits: ApiCredit[];
  videos: ApiVideo[];
  externalIds: ApiExternalId[];
  offers: ApiOffer[];
  recommendations: ApiTitleSummary[];
  library: ApiLibraryEntry | null;
  nextUp: ApiNextUp | null;
  stale: boolean;
  lastCheckedAt: number | null;
  demo: boolean;
}

export interface ApiSection {
  id: string;
  title: string;
  kind: string;
  items: ApiTitleSummary[];
  stale: boolean;
}

export interface HomePayload {
  sections: ApiSection[];
  region: string;
  generatedAt: number;
  stale: boolean;
  demo: boolean;
}

export interface SearchPage {
  query: string;
  page: number;
  totalPages: number;
  totalResults: number;
  items: ApiTitleSummary[];
  localOnly: boolean;
  stale: boolean;
  demo: boolean;
}

export interface SearchInput {
  query: string;
  page?: number;
  kind?: MediaKind;
}

export interface BrowseInput {
  kind: BrowseScope;
  region?: string;
  language?: string;
  service?: string | null;
  genre?: number | null;
  year?: number | null;
  sort?: BrowseSort;
  page?: number;
  perPage?: number;
}

export interface BrowsePage {
  items: ApiTitleSummary[];
  page: number;
  totalPages: number;
  totalResults: number;
  hasNext: boolean;
  perPage: number;
  kind: BrowseScope;
  region: string;
  source: string;
  stale: boolean;
  demo: boolean;
}

export interface ContinueListInput {
  includeCompleted?: boolean;
  limit?: number;
}

export interface ApiContinueEntry {
  title: ApiTitleSummary;
  progress: ProgressSummary | null;
  nextEpisode: ApiNextUp | null;
  totalEpisodes: number;
  lastSource: string;
  /** Display name when the last source names an installed extension package. */
  sourceLabel?: string;
  updatedAt: number;
}

export interface CalendarInput {
  from?: string;
  to?: string;
  days?: number;
  timezoneOffsetMinutes?: number;
  region?: string;
}

export interface ApiCalendarEntry {
  id: string;
  title: ApiTitleSummary;
  season: number;
  episode: number;
  name: string;
  overview: string;
  stillPath: string | null;
  airDate: string;
  airsAt: number;
  kind: "next" | "last";
  beyondWindow: boolean;
}

export interface CalendarPayload {
  entries: ApiCalendarEntry[];
  windowStart: number;
  windowEnd: number;
  fromDate: string;
  toDate: string;
  region: string;
  timezoneOffset: number;
  source: string;
  stale: boolean;
  demo: boolean;
}

export interface TitleDetailInput {
  id: string;
}

export interface SeasonDetailInput {
  titleId: string;
  season: number;
}

export interface LibraryListInput {
  status?: LibraryStatus;
  query?: string;
  limit?: number;
}

export interface LibraryUpsertInput {
  titleId: string;
  status: LibraryStatus;
  rating?: number | null;
  favorite?: boolean | null;
  notes?: string | null;
}

export interface ProgressSetInput {
  titleId: string;
  episodeId?: string | null;
  positionSec: number;
  durationSec: number;
  completed?: boolean | null;
}

export interface HistoryListInput {
  limit?: number;
  before?: number;
}

export interface HistoryClearResult {
  cleared: number;
}

export type PlaybackKind = "mp4" | "webm" | "hls" | "mkv";

/** Who decodes a variant. Native plans never reach the HTML5 player. */
export type PlaybackDecoder = "web" | "native";

export interface PlaybackFormatHint {
  container: string | null;
  videoCodec: string | null;
  audioCodec: string | null;
  confidence: "known" | "declared" | "unknown";
}

export interface PlaybackSubtitle {
  id: string;
  language: string;
  label: string;
  url: string;
  burnIn: boolean;
}

export interface PlaybackVariant {
  id: string;
  label: string;
  url: string;
  kind: PlaybackKind;
  decoder: PlaybackDecoder;
  format?: PlaybackFormatHint;
  /** Opaque TEXT handle, 32 lowercase hex. Never a URL. */
  nativeSessionId?: string;
  height?: number;
  bitrate?: number;
}

/** The PlaySessionId pinned in a quality variant's token-free proxy URL. */
export function playbackVariantSessionId(
  variant: PlaybackVariant | null | undefined,
): string | null {
  if (!variant) return null;
  try {
    return new URL(variant.url).searchParams.get("PlaySessionId") || null;
  } catch {
    return null;
  }
}

export interface PlaybackHeader {
  name: string;
  value: string;
}

export interface PlaybackPlan {
  titleId: string;
  title: string;
  year: number;
  url: string;
  kind: PlaybackKind;
  variants: PlaybackVariant[];
  defaultVariantId: string;
  durationSec: number;
  poster: string;
  subtitles: PlaybackSubtitle[];
  headers: PlaybackHeader[];
  licenseLabel: string;
  licenseUrl: string;
  sourcePage: string;
  sourceName: string;
  playSessionId?: string;
  mediaSourceId?: string;
  itemId?: string;
  serverId?: string;
  resumePositionSec?: number;
  preview?: boolean;
}

export interface MediaProgressInput {
  serverId: string;
  itemId: string;
  event: "playing" | "progress" | "stopped";
  positionSec: number;
  durationSec: number;
  paused?: boolean;
  playSessionId?: string | null;
  played?: boolean;
  mediaSourceId?: string | null;
}

export interface MediaProgressResult {
  serverId: string;
  itemId: string;
  positionSec: number;
  durationSec: number;
  played: boolean;
  reported: boolean;
  message?: string;
}

export interface PlayerSourceOpenResult {
  url: string;
  displayHost: string;
}

export type OfferLinkKind = "search" | "watch-page";

export interface OfferOpenInput {
  titleId: string;
  providerId: string;
  offerLink?: string | null;
  kind?: OfferLinkKind | null;
}

export interface OfferOpenResult {
  url: string;
  displayHost: string;
  provider: string;
  providerName: string;
  kind: OfferLinkKind;
}

export type DefaultQuality = "auto" | "4k" | "1080p" | "720p" | "480p";

export interface AppSettings {
  region: string;
  language: string;
  theme: string;
  defaultQuality: DefaultQuality;
  onboardingComplete: boolean;
  subscribedProviders: string[];
  localServers: string[];
}

export interface SettingsPatch {
  region?: string;
  language?: string;
  theme?: string;
  defaultQuality?: DefaultQuality;
  onboardingComplete?: boolean;
  subscribedProviders?: string[];
  localServers?: string[];
}

export interface SourceState {
  tmdbEnabled: boolean;
  subscribedProviders: string[];
  localServers: string[];
}

export interface Bootstrap {
  appVersion: string;
  schemaVersion: number;
  demoMode: boolean;
  region: string;
  language: string;
  theme: string;
  onboardingComplete: boolean;
  settings: AppSettings;
  tmdbKeyPresent: boolean;
  tmdbKeyKind: string;
  providers: ApiProvider[];
  sources: SourceState;
  mediaServers: MediaServerSummary[];
}

export interface TmdbKeyResult {
  keyPresent: boolean;
  keyKind: string;
  demoMode: boolean;
}

export interface TmdbTestResult {
  ok: boolean;
  keyKind: string;
  message: string;
  checkedAt: number;
}

export type MediaServerKind = "jellyfin" | "plex";

export interface MediaServerSummary {
  id: string;
  kind: MediaServerKind;
  name: string;
  baseUrl: string;
  userId: string;
  userName: string | null;
  version: string | null;
  movieLibraries: number | null;
  showLibraries: number | null;
  createdAt: number;
  lastSeenAt: number | null;
  tokenPresent: boolean;
}

export interface MediaServerAddInput {
  baseUrl: string;
  kind?: MediaServerKind;
  username?: string;
  password?: string;
  token?: string;
  name?: string | null;
  allowPrivateNetwork?: boolean;
}

export interface PlexPinStart {
  id: string;
  code: string;
  expiresAt: string | null;
}

export interface JellyfinQuickConnectStartInput {
  baseUrl: string;
  allowPrivateNetwork: boolean;
}

/** The handle is a Rust-side key. The Quick Connect secret never crosses IPC. */
export interface JellyfinQuickConnectStart {
  handle: string;
  code: string;
  approveUrl: string;
  serverName: string;
  version: string;
}

export type JellyfinQuickConnectPoll =
  | { status: "waiting" }
  | { status: "approved"; server: MediaServerSummary }
  | { status: "expired" };

export const JELLYFIN_QUICK_CONNECT_DISABLED =
  "This server does not offer Quick Connect. Use the password form.";

export interface MediaServerBrowseInput {
  serverId: string;
  parentId?: string | null;
  query?: string | null;
  page?: number;
  perPage?: number;
}

export interface MediaServerHealth {
  serverId: string;
  kind: MediaServerKind;
  ok: boolean;
  serverName: string;
  version: string;
  userName: string;
  movieLibraries: number | null;
  showLibraries: number | null;
  checkedAt: number;
  message: string;
}

/** The token-free outcome of opening a server's web interface. The web
 *  backend returns the validated url for the browser to open; the desktop
 *  backend opens it itself and leaves url absent. */
export interface MediaServerOpenResult {
  displayHost: string;
  url?: string;
}

/** A validated external link returned by the web backend. */
export interface MediaOpenLink {
  url: string;
  displayHost: string;
}

export type MediaItemKind =
  | "movie"
  | "series"
  | "season"
  | "episode"
  | "view"
  | "folder";

export interface MediaItem {
  id: string;
  serverId: string;
  itemId: string;
  kind: MediaItemKind;
  title: string;
  year: number | null;
  overview: string | null;
  posterUrl: string | null;
  backdropUrl: string | null;
  runtimeSec: number | null;
  parentId: string | null;
  seriesId: string | null;
  season: number | null;
  episode: number | null;
  playedPercent: number | null;
  libraryType?: "movie" | "show" | string | null;
  lastSyncedAt: number;
}

export interface MediaItemPage {
  serverId: string;
  parentId: string | null;
  parent: MediaItem | null;
  items: MediaItem[];
  page: number;
  hasNext: boolean;
  total: number;
  source: string;
  stale: boolean;
  fetchedAt: number;
}

export interface MediaContinueListInput {
  limit?: number;
}

/** One saved media-server position for the Continue watching rail. */
export interface MediaContinueEntry {
  id: string;
  serverId: string;
  serverKind: MediaServerKind;
  serverName: string;
  item: MediaItem;
  positionSec: number;
  durationSec: number;
  percent: number;
  updatedAt: number;
}

export type DemoJellyfinState = "connected" | "empty" | "setup";
export type DemoPlexState = "connected" | "empty" | "setup";

export type ExtensionTrust = "builtin" | "verified" | "community" | "local";
export type ExtensionCapability =
  | "catalog"
  | "metadata"
  | "availability"
  | "stream"
  | "pstream";
export type ExtensionOp =
  | "health.check"
  | "catalog.list"
  | "catalog.search"
  | "metadata.get"
  | "availability.list"
  | "stream.resolve"
  | "pstream.resolve"
  | "pstream.embed";
export type ExtensionLegalKind =
  | "public-domain"
  | "creative-commons"
  | "user-library"
  | "official-free"
  | "local-files"
  | "third-party-explicit"
  | "unknown";

export interface ExtensionHealth {
  extensionId: string;
  ok: boolean;
  checkedAt: number;
  durationMs: number;
  message: string;
}

export interface AetherMeta {
  fourK: boolean;
  dualAudio: boolean;
  subtitles: boolean;
  ads: boolean;
}

export interface ExtensionInfo {
  id: string;
  name: string;
  version: string;
  apiVersion: string;
  kind: string;
  trust: ExtensionTrust;
  source: "builtin" | "sideload";
  enabled: boolean;
  capabilities: ExtensionCapability[];
  legalKind: ExtensionLegalKind;
  description: string;
  storageKb: number;
  installedAt: number;
  updatedAt: number;
  codeSha256: string;
  lastError: string | null;
  lastHealth: ExtensionHealth | null;
  /**
   * Whether the package defines `pstream.embed`. False means it can only hand
   * a source link to the browser; Marquee cannot play that link itself.
   */
  embedResolver: boolean;
  aether?: AetherMeta | null;
  /** True on a member's copy of a package the install owner added. */
  ownerManaged?: boolean;
}

export interface AetherImportResult {
  installed: string[];
  dropped: number;
  warnings: string[];
}

export interface ForkRegistryEntryPreview {
  id: string;
  name: string;
  version: string;
  kind: "source" | "embed";
  hosts: string[];
  meta: AetherMeta | null;
  installable: boolean;
  generated: boolean;
  note: string | null;
}

export interface ForkRegistryPreview {
  registry: string;
  sourceUrl: string;
  version: string;
  sources: ForkRegistryEntryPreview[];
  dropped: number;
  warnings: string[];
}

export type CloudstreamEntryKind = "source" | "installer" | "unsupported";

export interface CloudstreamEntryPreview {
  id: string;
  name: string;
  version: string;
  kind: CloudstreamEntryKind;
  hosts: string[];
  legalKind: ExtensionLegalKind;
  installable: boolean;
  generated: boolean;
  note: string | null;
}

export interface CloudstreamPreview {
  registry: string;
  sourceUrl: string;
  version: string;
  entries: CloudstreamEntryPreview[];
  dropped: number;
  warnings: string[];
}

export interface ExtensionUpdateDiff {
  previousVersion: string;
  nextVersion: string;
  codeChanged: boolean;
  nameChanged: boolean;
  descriptionChanged: boolean;
  capabilitiesAdded: string[];
  capabilitiesRemoved: string[];
  hostsAdded: string[];
  hostsRemoved: string[];
  originsAdded: string[];
  originsRemoved: string[];
  networkBefore: boolean;
  networkAfter: boolean;
  storageKbBefore: number;
  storageKbAfter: number;
  legalKindBefore: string;
  legalKindAfter: string;
  permissionWidened: boolean;
}

export interface ExtensionInspect {
  token: string;
  id: string;
  name: string;
  version: string;
  apiVersion: string;
  description: string;
  capabilities: ExtensionCapability[];
  legalKind: ExtensionLegalKind;
  network: boolean;
  networkHosts: string[];
  mediaOrigins: string[];
  storageKb: number;
  codeBytes: number;
  archiveBytes: number;
  codeSha256: string;
  iconPresent: boolean;
  trust: ExtensionTrust;
  existingId: string | null;
  existingTrust: ExtensionTrust | null;
  update: ExtensionUpdateDiff | null;
}

export interface ExtensionCatalogItem {
  id: string;
  title: string;
  year: number | null;
  kind: "movie" | "series" | "clip" | null;
  overview: string | null;
  runtimeSec: number | null;
  artworkUrl: string | null;
  licenseLabel: string;
  licenseUrl: string;
  sourcePage: string;
}

export interface ExtensionAvailabilityItem {
  id: string;
  regions: string[];
  monetization: "free" | "library";
  provider: string;
}

export interface ExtensionStream {
  id: string;
  url: string;
  kind: "mp4" | "hls";
  licenseLabel: string;
  licenseUrl: string;
  sourcePage: string;
  sourceName: string;
}

export interface PstreamHeader {
  name: string;
  value: string;
}

export interface PstreamCaption {
  url: string;
  lang: string;
  label: string;
}

export interface PstreamStream {
  url: string;
  kind: "mp4" | "hls";
  headers: PstreamHeader[];
  captions: PstreamCaption[];
  needsProxy: boolean;
  sourceLabel?: string;
}

export interface PstreamPickerCaption {
  url: string;
  lang: string;
  label: string;
}

export interface PstreamPickerStream {
  url: string;
  kind: "mp4" | "hls";
  needsProxy: boolean;
  hasCaptions: boolean;
  captions: PstreamPickerCaption[];
  sourceLabel: string;
  /** Per-row quality label from the pack, when it sent one. */
  qualityLabel?: string;
  extensionId: string;
  extensionName: string;
  streamIndex: number;
  /**
   * Checking until the probe answers, then alive, unknown or dead. Unknown
   * rows stay visible after the alive rows; dead rows are hidden.
   */
  verifyState?: "checking" | PstreamVerifyState;
  /** Who decodes this row, from the bounded sniff when one ran. */
  decoder?: PlaybackDecoder;
  /** The closed-vocabulary format summary. Never a URL or a raw header. */
  format?: PlaybackFormatHint;
}

export interface PstreamPickerGroup {
  extensionId: string;
  extensionName: string;
  streams: PstreamPickerStream[];
  embeds: string[];
  embedResolvers: (string | null)[];
}

export interface ExtensionPstreamInput {
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  imdbId?: string | null;
}

export interface ExtensionPlanInput {
  extensionId: string;
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  streamIndex: number;
  /**
   * Which `embeds` row from `pstream.resolve` to resolve through the package's
   * `pstream.embed`. The page sends an index, never a URL: Rust reloads the
   * resolve result and picks the link itself.
   */
  embedIndex?: number | null;
  startPositionSec?: number | null;
}

/**
 * One web-mode source-link open. The page sends the extension id, the
 * title ids and the index of one `embeds` row, never a URL: the web
 * backend re-runs the package resolve in the caller's tenant and returns
 * the validated link for the browser to open.
 */
export interface ExtensionOpenLinkInput {
  extensionId: string;
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  imdbId?: string | null;
  embedIndex: number;
}

export interface ExtensionVerifyInput {
  extensionId: string;
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  imdbId?: string | null;
}

export type PstreamVerifyState = "alive" | "unknown" | "dead";

export interface ExtensionVerifyRow {
  index: number;
  kind: "mp4" | "hls";
  alive: boolean;
  detail?: string;
  decoder: PlaybackDecoder;
  format: PlaybackFormatHint;
}

export interface ExtensionVerifyResult {
  results: ExtensionVerifyRow[];
  verifiedAt: number;
}

/** One user assisted browser check, for a source behind a challenge page. */
export type BrowserCheckState =
  | "waiting"
  | "solved"
  | "cancelled"
  | "timedOut"
  | "failed";

/**
 * The probe answer. An empty handle means the source did not answer with a
 * challenge, so the ordinary source error stands.
 */
export interface BrowserCheckProbe {
  handle: string;
  required: boolean;
  sourceName: string;
}

/**
 * The poll answer. `streamUrl` is the same URL the check probed (a loopback
 * URL on desktop, the same-origin entry URL on the web), never the signed
 * upstream URL. `pageUrl` is set only by open on the web: the challenged
 * page the person opens in their own browser.
 */
export interface BrowserCheckStatus {
  state: BrowserCheckState;
  streamUrl?: string;
  kind?: "mp4" | "hls";
  pageUrl?: string;
}

/**
 * Rust stores an unanswered row as `unverified` detail with `alive: false`.
 * A timeout and a row the total budget never started are both unknown: they
 * stay visible and may still play. Only a status, a connection error or a body
 * sniff failure is dead.
 */
export function verifyRowState(row: ExtensionVerifyRow): PstreamVerifyState {
  if (row.alive) return "alive";
  return row.detail === "unverified" ? "unknown" : "dead";
}

export interface ExtensionProgressInput {
  extensionId: string;
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  event: "playing" | "progress" | "stopped";
  positionSec: number;
  durationSec: number;
  paused?: boolean;
}

export interface PstreamPendingSelection {
  extensionId: string;
  tmdbId: number;
  type: "movie" | "series";
  season: number | null;
  episode: number | null;
  streamIndex: number;
  embedIndex: number | null;
  titleId: string;
}

export interface ExtensionRunResult {
  extensionId: string;
  op: ExtensionOp;
  items: ExtensionCatalogItem[];
  availability: ExtensionAvailabilityItem[];
  metadata: ExtensionCatalogItem | null;
  stream: ExtensionStream | null;
  pstreams: PstreamStream[];
  embeds: string[];
  embedResolvers: (string | null)[];
  health: ExtensionHealth | null;
  dropped: number;
}

export interface ExtensionLogEntry {
  id: number;
  level: "info" | "warn" | "error";
  message: string;
  createdAt: number;
}

export interface StremioAddonInfo {
  id: string;
  name: string;
  version: string;
  manifestUrl: string;
  resources: string[];
  types: string[];
  prefixes: string[];
  enabled: boolean;
  installedAt: number;
  updatedAt: number;
}

export interface StremioAddonHealth {
  addonId: string;
  ok: boolean;
  checkedAt: number;
  durationMs: number;
  message: string;
}

export interface StremioStreamsInput {
  titleId: string;
  season?: number | null;
  episode?: number | null;
}

export type StremioStreamKind = "mp4" | "webm" | "hls";

export interface StremioSubtitle {
  id: string;
  url: string;
  lang: string;
  label: string;
}

export interface StremioStreamItem {
  addonId: string;
  addonName: string;
  name: string;
  title: string;
  playable: boolean;
  url?: string | null;
  kind?: StremioStreamKind | null;
  externalUrl?: string | null;
  subtitles: StremioSubtitle[];
}

export interface StremioStreamsResult {
  videoId: string;
  stremioType: string;
  streams: StremioStreamItem[];
  queriedAddons: string[];
  catalogOnlyAddons: string[];
}

export type CatalogueTitle = Title & {
  inLibrary: boolean;
  progress?: ProgressSummary;
};

export interface CatalogueDetail extends CatalogueTitle {
  originalTitle: string | null;
  tagline: string | null;
  seasons: ApiSeasonSummary[];
  credits: ApiCredit[];
  videos: ApiVideo[];
  externalIds: ApiExternalId[];
  offers: ApiOffer[];
  recommendations: CatalogueTitle[];
  library: CatalogueLibraryEntry | null;
  nextUp: ApiNextUp | null;
  stale: boolean;
  lastCheckedAt: number | null;
  demo: boolean;
}

export interface CatalogueLibraryEntry extends Omit<ApiLibraryEntry, "title"> {
  title?: CatalogueTitle;
}

export interface CatalogueHistoryEntry extends Omit<ApiHistoryEntry, "title"> {
  title: CatalogueTitle;
}

export interface CatalogueContinueEntry extends Omit<ApiContinueEntry, "title"> {
  title: CatalogueTitle;
}

export interface CatalogueCalendarEntry extends Omit<ApiCalendarEntry, "title"> {
  title: CatalogueTitle;
}

const DEMO_NOW = Math.floor(Date.now() / 1000);
const DEMO_JELLYFIN_SERVER_ID = "demo-jellyfin";
const DEMO_PLEX_SERVER_ID = "demo-plex";
const PREVIEW_EXTENSION_ID = "app.marquee.public-domain";

const PREVIEW_EXTENSION_ITEMS: ExtensionCatalogItem[] = [
  {
    id: "public-domain:night-of-the-living-dead-1968",
    title: "Night of the Living Dead",
    year: 1968,
    kind: "movie",
    overview:
      "George A. Romero's 1968 feature, streamed from the Internet Archive under its Public Domain Mark.",
    runtimeSec: 5717,
    artworkUrl:
      "https://archive.org/services/img/night-of-the-living-dead-1968_202508",
    licenseLabel: "Public domain in the United States - Public Domain Mark 1.0",
    licenseUrl: "https://creativecommons.org/publicdomain/mark/1.0/",
    sourcePage:
      "https://archive.org/details/night-of-the-living-dead-1968_202508",
  },
  {
    id: "public-domain:sintel-trailer",
    title: "Sintel trailer",
    year: 2010,
    kind: "clip",
    overview:
      "The trailer for the Blender Foundation's open movie, used as a CC BY playback sample.",
    runtimeSec: 52,
    artworkUrl: null,
    licenseLabel: "CC BY 3.0 - Blender Foundation",
    licenseUrl: "https://creativecommons.org/licenses/by/3.0/",
    sourcePage: "https://media.w3.org/2010/05/sintel/",
  },
  {
    id: "public-domain:flower",
    title: "Flower",
    year: 0,
    kind: "clip",
    overview:
      "A short CC0 video from MDN Web Docs, kept as the smallest playback smoke source.",
    runtimeSec: 30,
    artworkUrl: null,
    licenseLabel: "CC0 1.0 - MDN Web Docs",
    licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
    sourcePage: "https://developer.mozilla.org/en-US/docs/Web/HTML/Element/video",
  },
];

const PREVIEW_COMMUNITY_ITEMS: ExtensionCatalogItem[] = [
  {
    id: "community-sample:sintel-trailer",
    title: "Sintel trailer",
    year: 2010,
    kind: "clip",
    overview:
      "The trailer for the Blender Foundation's open movie, used as a CC BY playback sample.",
    runtimeSec: 52,
    artworkUrl: null,
    licenseLabel: "CC BY 3.0 - Blender Foundation",
    licenseUrl: "https://creativecommons.org/licenses/by/3.0/",
    sourcePage: "https://media.w3.org/2010/05/sintel/",
  },
  {
    id: "community-sample:flower",
    title: "Flower",
    year: 0,
    kind: "clip",
    overview:
      "A short CC0 video from MDN Web Docs, kept as the smallest playback smoke source.",
    runtimeSec: 30,
    artworkUrl: null,
    licenseLabel: "CC0 1.0 - MDN Web Docs",
    licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
    sourcePage: "https://developer.mozilla.org/en-US/docs/Web/HTML/Element/video",
  },
];

const PREVIEW_STREAMS: Record<string, ExtensionStream> = {
  "public-domain:night-of-the-living-dead-1968": {
    id: "public-domain:night-of-the-living-dead-1968",
    url: "https://archive.org/download/night-of-the-living-dead-1968_202508/Night%20of%20the%20Living%20Dead%201968.mp4",
    kind: "mp4",
    licenseLabel: "Public domain in the United States - Public Domain Mark 1.0",
    licenseUrl: "https://creativecommons.org/publicdomain/mark/1.0/",
    sourcePage:
      "https://archive.org/details/night-of-the-living-dead-1968_202508",
    sourceName: "Internet Archive",
  },
  "public-domain:sintel-trailer": {
    id: "public-domain:sintel-trailer",
    url: "https://media.w3.org/2010/05/sintel/trailer.mp4",
    kind: "mp4",
    licenseLabel: "CC BY 3.0 - Blender Foundation",
    licenseUrl: "https://creativecommons.org/licenses/by/3.0/",
    sourcePage: "https://media.w3.org/2010/05/sintel/",
    sourceName: "W3C media examples",
  },
  "public-domain:flower": {
    id: "public-domain:flower",
    url: "https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4",
    kind: "mp4",
    licenseLabel: "CC0 1.0 - MDN Web Docs",
    licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
    sourcePage: "https://developer.mozilla.org/en-US/docs/Web/HTML/Element/video",
    sourceName: "MDN Web Docs",
  },
  "community-sample:sintel-trailer": {
    id: "community-sample:sintel-trailer",
    url: "https://media.w3.org/2010/05/sintel/trailer.mp4",
    kind: "mp4",
    licenseLabel: "CC BY 3.0 - Blender Foundation",
    licenseUrl: "https://creativecommons.org/licenses/by/3.0/",
    sourcePage: "https://media.w3.org/2010/05/sintel/",
    sourceName: "W3C media examples",
  },
  "community-sample:flower": {
    id: "community-sample:flower",
    url: "https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4",
    kind: "mp4",
    licenseLabel: "CC0 1.0 - MDN Web Docs",
    licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
    sourcePage: "https://developer.mozilla.org/en-US/docs/Web/HTML/Element/video",
    sourceName: "MDN Web Docs",
  },
};

const PREVIEW_COMMUNITY_ID = "app.marquee.community-sample";
const PREVIEW_STREMIO_ID = "com.example.preview-streams";
const previewExtensionHealth: Record<string, ExtensionHealth | null> = {
  [PREVIEW_EXTENSION_ID]: null,
  [PREVIEW_COMMUNITY_ID]: null,
};
const previewExtensionEnabled: Record<string, boolean> = {
  [PREVIEW_EXTENSION_ID]: true,
  [PREVIEW_COMMUNITY_ID]: false,
};
const previewStremioEnabled: Record<string, boolean> = {
  [PREVIEW_STREMIO_ID]: true,
};
const previewStremioHealth: Record<string, StremioAddonHealth | null> = {
  [PREVIEW_STREMIO_ID]: null,
};
let previewExtensionLogSeq = 3;
const previewExtensionLogs: Record<string, ExtensionLogEntry[]> = {
  [PREVIEW_EXTENSION_ID]: [
    {
      id: 2,
      level: "info",
      message:
        "Built-in sample registered: 4 capabilities, 3 catalog items, network false.",
      createdAt: DEMO_NOW,
    },
    {
      id: 1,
      level: "info",
      message:
        "Manifest v1 accepted for app.marquee.public-domain from the compiled-in package.",
      createdAt: DEMO_NOW - 2,
    },
  ],
  [PREVIEW_COMMUNITY_ID]: [
    {
      id: previewExtensionLogSeq++,
      level: "info",
      message:
        "Preview row only. The community sample is not installed in the browser.",
      createdAt: DEMO_NOW,
    },
  ],
};

function previewExtensionLog(extensionId: string, level: ExtensionLogEntry["level"], message: string): void {
  previewExtensionLogs[extensionId] = [
    {
      id: ++previewExtensionLogSeq,
      level,
      message,
      createdAt: Math.floor(Date.now() / 1000),
    },
    ...(previewExtensionLogs[extensionId] ?? []),
  ].slice(0, 200);
}

function previewExtensionInfo(extensionId: string): ExtensionInfo {
  if (extensionId === PREVIEW_COMMUNITY_ID) {
    return {
      id: PREVIEW_COMMUNITY_ID,
      name: "Community Sample",
      version: "1.0.0",
      apiVersion: "1.0",
      kind: "provider",
      trust: "community",
      source: "sideload",
      enabled: previewExtensionEnabled[PREVIEW_COMMUNITY_ID] ?? false,
      capabilities: ["catalog", "metadata", "stream"],
      legalKind: "creative-commons",
      description:
        "An unsigned community sample: the Sintel trailer and Flower clips, with their Creative Commons licenses shown.",
      storageKb: 128,
      installedAt: DEMO_NOW - 1_800,
      updatedAt: DEMO_NOW - 1_800,
      codeSha256: "9f3c5ad1b7e24c0a8d6f1e3b5c7a9d2e4f6a8b0c1d3e5f7a9b2c4d6e8f0a1b3c",
      lastError: null,
      lastHealth: previewExtensionHealth[PREVIEW_COMMUNITY_ID] ?? null,
      embedResolver: false,
      aether: null,
    };
  }
  return {
    id: PREVIEW_EXTENSION_ID,
    name: "Public Domain",
    version: "1.0.0",
    apiVersion: "1.0",
    kind: "provider",
    trust: "builtin",
    source: "builtin",
    enabled: previewExtensionEnabled[PREVIEW_EXTENSION_ID] ?? true,
    capabilities: ["catalog", "metadata", "availability", "stream"],
    legalKind: "public-domain",
    description:
      "A small legal sample: Night of the Living Dead, the Sintel trailer and Flower, with their licenses shown.",
    storageKb: 256,
    installedAt: DEMO_NOW - 86_400,
    updatedAt: DEMO_NOW - 3_600,
    codeSha256: "preview-built-in",
    lastError: null,
    lastHealth: previewExtensionHealth[PREVIEW_EXTENSION_ID] ?? null,
    embedResolver: false,
    aether: null,
  };
}

function previewStremioInfo(addonId: string): StremioAddonInfo {
  if (addonId === PREVIEW_STREMIO_ID) {
    return {
      id: PREVIEW_STREMIO_ID,
      name: "Preview Streams",
      version: "1.0.0",
      manifestUrl: "https://addons.example.com/manifest.json",
      resources: ["stream"],
      types: ["movie", "series"],
      prefixes: ["tt"],
      enabled: previewStremioEnabled[PREVIEW_STREMIO_ID] ?? true,
      installedAt: DEMO_NOW - 86_400,
      updatedAt: DEMO_NOW - 3_600,
    };
  }
  return {
    id: addonId,
    name: "Preview Streams",
    version: "1.0.0",
    manifestUrl: "https://addons.example.com/manifest.json",
    resources: ["stream"],
    types: ["movie"],
    prefixes: ["tt"],
    enabled: false,
    installedAt: DEMO_NOW - 86_400,
    updatedAt: DEMO_NOW - 3_600,
  };
}

function previewStremioStreams(): StremioStreamsResult {
  return {
    videoId: "tt0137523",
    stremioType: "movie",
    streams: [
      {
        addonId: PREVIEW_STREMIO_ID,
        addonName: "Preview Streams",
        name: "Sample 1080p",
        title: "Verified HTTPS MP4 with English subtitles.",
        playable: true,
        url: "https://media.w3.org/2010/05/sintel/trailer.mp4",
        kind: "mp4",
        externalUrl: null,
        subtitles: [
          {
            id: "preview-en",
            url: "https://cdn.example.com/sintel-en.vtt",
            lang: "en",
            label: "English",
          },
        ],
      },
      {
        addonId: PREVIEW_STREMIO_ID,
        addonName: "Preview Streams",
        name: "Watch page",
        title: "Opens in your browser. Never plays inside Marquee.",
        playable: false,
        url: null,
        kind: null,
        externalUrl: "https://watch.example.com/title/tt0137523",
        subtitles: [],
      },
    ],
    queriedAddons: [PREVIEW_STREMIO_ID],
    catalogOnlyAddons: [],
  };
}

function previewExtensionRun(
  extensionId: string,
  op: ExtensionOp,
  args?: Record<string, unknown> | null,
): ExtensionRunResult {
  const items =
    extensionId === PREVIEW_COMMUNITY_ID
      ? PREVIEW_COMMUNITY_ITEMS
      : PREVIEW_EXTENSION_ITEMS;
  const result: ExtensionRunResult = {
    extensionId,
    op,
    items: [],
    availability: [],
    metadata: null,
    stream: null,
    pstreams: [],
    embeds: [],
    embedResolvers: [],
    health: null,
    dropped: 0,
  };
  const query = String(args?.query ?? "").trim().toLowerCase();
  const id = String(args?.id ?? "");
  switch (op) {
    case "catalog.list":
      result.items = items;
      previewExtensionLog(extensionId, "info", `catalog.list returned ${result.items.length} legal items.`);
      break;
    case "catalog.search":
      result.items = query
        ? items.filter((item) =>
            [item.title, item.overview, item.licenseLabel]
              .join(" ")
              .toLowerCase()
              .includes(query),
          )
        : items;
      previewExtensionLog(extensionId, "info", `catalog.search("${query}") returned ${result.items.length} items.`);
      break;
    case "metadata.get": {
      const item = items.find((entry) => entry.id === id);
      if (!item) throw previewExtensionError("That item is not in this sample catalogue.");
      result.metadata = item;
      previewExtensionLog(extensionId, "info", `metadata.get resolved ${item.title}.`);
      break;
    }
    case "availability.list":
      result.availability = items.map((item) => ({
        id: item.id,
        regions: ["US", "GB", "CA"],
        monetization: "free" as const,
        provider: previewExtensionInfo(extensionId).name,
      }));
      previewExtensionLog(extensionId, "info", `availability.list returned free regions for ${items.length} items.`);
      break;
    case "stream.resolve": {
      const stream = PREVIEW_STREAMS[id];
      if (!stream || !items.some((item) => item.id === id)) {
        throw previewExtensionError("That item is not in this sample catalogue.");
      }
      result.stream = stream;
      previewExtensionLog(extensionId, "info", `stream.resolve returned an allowlisted https mp4 for ${stream.id}.`);
      break;
    }
    case "pstream.resolve":
      previewExtensionLog(extensionId, "info", "pstream.resolve is desktop only in this preview.");
      break;
    case "health.check":
      throw previewExtensionError("Use the Health check control for a health result.");
  }
  return result;
}

export function previewCommunityInspection(): ExtensionInspect {
  return {
    token: "preview-permission-sheet",
    id: PREVIEW_COMMUNITY_ID,
    name: "Community Sample",
    version: "1.0.0",
    apiVersion: "1.0",
    description:
      "An unsigned community sample: the Sintel trailer and Flower clips, with their Creative Commons licenses shown.",
    capabilities: ["catalog", "metadata", "stream"],
    legalKind: "creative-commons",
    network: false,
    networkHosts: ["media.w3.org", "interactive-examples.mdn.mozilla.net"],
    mediaOrigins: [
      "https://media.w3.org",
      "https://interactive-examples.mdn.mozilla.net",
    ],
    storageKb: 128,
    codeBytes: 2_436,
    archiveBytes: 3_280,
    codeSha256: "9f3c5ad1b7e24c0a8d6f1e3b5c7a9d2e4f6a8b0c1d3e5f7a9b2c4d6e8f0a1b3c",
    iconPresent: true,
    trust: "community",
    existingId: null,
    existingTrust: null,
    update: null,
  };
}

function previewExtensionError(message: string): ApiCallError {
  return new ApiCallError({
    code: "EXT_INVALID",
    message,
    diagnosticsId: "browser-preview",
  });
}

let demoCatalogueOverride = false;
let demoJellyfinState: DemoJellyfinState = "connected";
let demoPlexState: DemoPlexState = "connected";

export function setDemoJellyfinState(value: DemoJellyfinState): void {
  demoJellyfinState = value;
}

export function getDemoJellyfinState(): DemoJellyfinState {
  return demoJellyfinState;
}

export function setDemoPlexState(value: DemoPlexState): void {
  demoPlexState = value;
}

export function getDemoPlexState(): DemoPlexState {
  return demoPlexState;
}

export function setDemoCatalogueOverride(value: boolean): void {
  demoCatalogueOverride = value;
}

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

const PROVIDER_ID_SET = new Set<string>(PROVIDER_IDS);

const BRAND_COLORS: Record<ProviderId, string> = {
  netflix: "#e50914",
  "prime-video": "#00a8e1",
  "disney-plus": "#8fb9ff",
  max: "#7a8cff",
  hulu: "#1ce783",
  "paramount-plus": "#4b8bff",
  "apple-tv-plus": "#f7efe3",
  peacock: "#f5c518",
  crunchyroll: "#f47521",
  jellyfin: "#00a4dc",
  plex: "#e5a00d",
};

function isProviderId(value: string): value is ProviderId {
  return PROVIDER_ID_SET.has(value);
}

function isKnownAvailability(
  item: ApiAvailability,
): item is ApiAvailability & { providerId: ProviderId } {
  return isProviderId(item.providerId);
}

export async function getAppInfo(): Promise<AppInfo> {
  if (!hasBackend()) return previewAppInfo();
  try {
    return await call<AppInfo>("app_info", {});
  } catch (error) {
    // A web failure must surface as an error, never as preview data.
    if (isWebBackend()) throw error;
    return previewAppInfo();
  }
}

export async function bootstrap(): Promise<Bootstrap> {
  if (!hasBackend()) return demoBootstrap();
  return call<Bootstrap>("bootstrap", {});
}

export async function catalogHome(): Promise<HomePayload> {
  return withDemo(() => call<HomePayload>("catalog_home", {}), demoHome);
}

export async function catalogSearch(input: SearchInput): Promise<SearchPage> {
  return withDemo(
    () => call<SearchPage>("catalog_search", { input }),
    () => demoSearch(input),
  );
}

export async function catalogBrowse(input: BrowseInput): Promise<BrowsePage> {
  return withDemo(
    () => call<BrowsePage>("catalog_browse", { input }),
    () => demoBrowse(input),
  );
}

export async function continueList(
  input?: ContinueListInput,
  demo = false,
): Promise<ApiContinueEntry[]> {
  if (demo || demoCatalogueOverride || !hasBackend()) {
    return demoContinueList(input);
  }
  return call<ApiContinueEntry[]>("continue_list", { input: input ?? null });
}

export async function calendarRange(input: CalendarInput): Promise<CalendarPayload> {
  return withDemo(
    () => call<CalendarPayload>("calendar", { input }),
    () => demoCalendar(input),
  );
}

export async function titleDetail(input: TitleDetailInput): Promise<ApiTitleDetail> {
  // The public-domain title is a built-in local record, not a TMDB title.
  // It stays available beside a live catalogue without touching live tables.
  if (isCataloguePlayableTitle(input.id)) return demoDetail(input.id);
  return withDemo(
    () => call<ApiTitleDetail>("title_detail", { input }),
    () => demoDetail(input.id),
  );
}

export async function seasonDetail(input: SeasonDetailInput): Promise<ApiSeasonDetail> {
  return withDemo(
    () => call<ApiSeasonDetail>("season_detail", { input }),
    () => demoSeasonDetail(input.titleId, input.season),
  );
}

export async function providersList(): Promise<ApiProvider[]> {
  if (!hasBackend()) return demoApiProviders();
  return call<ApiProvider[]>("providers_list", {});
}

export async function libraryList(input?: LibraryListInput): Promise<ApiLibraryEntry[]> {
  if (!hasBackend()) return demoLibrary();
  return call<ApiLibraryEntry[]>("library_list", { input: input ?? null });
}

export async function libraryUpsert(input: LibraryUpsertInput): Promise<ApiLibraryEntry> {
  if (!hasBackend()) return demoLibraryUpsert(input);
  return call<ApiLibraryEntry>("library_upsert", { input });
}

export async function libraryRemove(titleId: string): Promise<void> {
  if (!hasBackend()) return;
  await call<void>("library_remove", { titleId });
}

export async function progressSet(input: ProgressSetInput): Promise<ProgressSummary> {
  if (!hasBackend() || isBuiltinPlayableTitle(input.titleId)) {
    return demoProgressSet(input);
  }
  return call<ProgressSummary>("progress_set", { input });
}

export async function historyList(input?: HistoryListInput): Promise<ApiHistoryEntry[]> {
  if (!hasBackend()) return demoHistory();
  return call<ApiHistoryEntry[]>("history_list", { input: input ?? null });
}

export async function historyClear(): Promise<HistoryClearResult> {
  if (!hasBackend()) return { cleared: demoProfile.history.length };
  return call<HistoryClearResult>("history_clear", {});
}

export async function offerOpen(input: OfferOpenInput): Promise<OfferOpenResult> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "OPENER_ERROR",
      message:
        "Offer links open through the desktop app. This browser preview handles them directly.",
      diagnosticsId: "browser-preview",
    });
  }
  const result = await call<OfferOpenResult>("offer_open", { input });
  // The desktop backend opens the offer page itself. The web backend
  // returns the validated token-free URL and the browser opens it here.
  // The page is only ever opened, never embedded or played.
  if (isWebBackend()) openExternalUrl(result.url);
  return result;
}

export interface MediaPlaybackPlanOptions {
  subtitleStreamId?: string | null;
  startPositionSec?: number | null;
  /** The one-time server fallback after the native surface fails. Plex only. */
  forceTranscode?: boolean;
}

/**
 * Browser preview only: `?challenge=success|cancel|timeout|hold|openFail`
 * stages the user assisted browser check against a demo source that cannot
 * play. The desktop build never reads it.
 */
type PreviewChallengeMode = "success" | "cancel" | "timeout" | "hold" | "openFail";
let previewChallengeOpenedAt = 0;
let previewChallengeDone = false;

function previewChallengeMode(): PreviewChallengeMode | null {
  if (previewChallengeDone) return null;
  if (typeof window === "undefined") return null;
  // The app routes on the hash, so `#/watch/...?challenge=hold` is the normal
  // shape. A plain query string works too.
  const hash = window.location.hash.replace(/^#/, "");
  const query = hash.includes("?")
    ? hash.slice(hash.indexOf("?") + 1)
    : window.location.search;
  const mode = new URLSearchParams(query).get("challenge");
  if (
    mode === "success" ||
    mode === "cancel" ||
    mode === "timeout" ||
    mode === "hold" ||
    mode === "openFail"
  ) {
    return mode;
  }
  return null;
}

function previewChallengeStreamUrl(): string {
  if (typeof window === "undefined") return "http://127.0.0.1:9/preview.m3u8";
  // The dev server answers this path with its HTML shell, so the probe fails
  // as "not a playlist" instead of a refused connection in the console.
  return `${window.location.origin}/preview.m3u8`;
}

function previewChallengePlan(plan: PlaybackPlan): PlaybackPlan {
  const url = previewChallengeStreamUrl();
  return {
    ...plan,
    kind: "hls",
    url,
    variants: [
      { id: "challenge", label: "CNO 1080P", url, kind: "hls", decoder: "web" },
    ],
    defaultVariantId: "challenge",
    itemId: "pstream:1:movie:0:0:0",
    sourceName: "app.marquee.cno",
    licenseLabel: "CNO Pstream stream",
  };
}

export async function playerSource(
  titleId: string,
  options: MediaPlaybackPlanOptions = {},
): Promise<PlaybackPlan> {
  const jellyfin = parseJellyfinItemId(titleId);
  if (jellyfin) {
    return mediaPlaybackPlan(jellyfin.serverId, jellyfin.itemId, options);
  }
  const plex = parsePlexItemId(titleId);
  if (plex) {
    return mediaPlaybackPlan(plex.serverId, plex.itemId, options);
  }
  if (!hasBackend()) {
    const plan = builtinPlaybackPlan(titleId);
    if (plan && previewChallengeMode()) return previewChallengePlan(plan);
    if (plan) return plan;
    throw new ApiCallError({
      code: "PLAYBACK_REJECTED",
      message:
        "That title has no verified, built-in source that Marquee may play.",
      diagnosticsId: "browser-preview",
    });
  }
  return sameOriginPlan(await call<PlaybackPlan>("player_source", { titleId }));
}

export async function mediaPlaybackPlan(
  serverId: string,
  itemId: string,
  options: MediaPlaybackPlanOptions = {},
): Promise<PlaybackPlan> {
  if (!hasBackend()) {
    const server = demoMediaServerList().find((entry) => entry.id === serverId);
    if (server?.kind === "plex") return demoPlexPlaybackPlan(serverId, itemId);
    return demoJellyfinPlaybackPlan(serverId, itemId);
  }
  return sameOriginPlan(await call<PlaybackPlan>("media_playback_plan", {
    serverId,
    itemId,
    subtitleStreamId: options.subtitleStreamId ?? null,
    startPositionSec:
      options.startPositionSec === null || options.startPositionSec === undefined
        ? null
        : Math.round(options.startPositionSec),
    forceTranscode: options.forceTranscode ?? null,
  }));
}

export async function mediaTranscodeStop(
  serverId: string,
  sessionId: string,
): Promise<void> {
  if (!hasBackend()) return;
  await call<void>("media_transcode_stop", { serverId, sessionId });
}

export async function mediaProgressSet(
  input: MediaProgressInput,
): Promise<MediaProgressResult> {
  if (!hasBackend()) {
    return {
      serverId: input.serverId,
      itemId: input.itemId,
      positionSec: input.positionSec,
      durationSec: input.durationSec,
      played: input.played ?? false,
      reported: false,
      message: "Preview only. No media server was contacted.",
    };
  }
  return call<MediaProgressResult>("media_progress_set", { input });
}

export interface NativeTrack {
  id: string;
  kind: "subtitle" | "audio";
  label: string;
  language: string;
  codec: string | null;
  channels: string | null;
  forced: boolean;
  default: boolean;
}

export interface NativeSessionInfo {
  sessionId: string;
  durationSec: number;
  positionSec: number;
  paused: boolean;
  subtitles: NativeTrack[];
  audio: NativeTrack[];
  defaultSubtitleId: string | null;
  defaultAudioId: string | null;
}

/** A typed intent. There is no raw mpv command name or option in this union. */
export type NativePlayerCommand =
  | { action: "play" }
  | { action: "pause" }
  | { action: "seek"; positionSec: number }
  | { action: "setVolume"; volume: number }
  | { action: "setMuted"; muted: boolean }
  | { action: "setSubtitle"; trackId: string | null }
  | { action: "setAudio"; trackId: string }
  | { action: "close" };

export async function playerNativeOpen(
  sessionId: string,
  startPositionSec: number | null,
): Promise<NativeSessionInfo> {
  return call<NativeSessionInfo>("player_native_open", {
    sessionId,
    startPositionSec,
  });
}

export async function playerNativeCommand(
  sessionId: string,
  command: NativePlayerCommand,
): Promise<void> {
  await call<void>("player_native_command", { sessionId, command });
}

/** Stop one native stream owned by the caller and free its encoder slot. */
export async function playerNativeClose(sessionId: string): Promise<void> {
  await call<void>("player_native_close", { sessionId });
}

/**
 * Open a validated external URL the web backend returned. The server never
 * opens anything itself, and the URL carries no token. A blocked pop-up is
 * the same typed opener error the preview path already used.
 */
function openExternalUrl(url: string): void {
  const opened = window.open(url, "_blank", "noopener,noreferrer");
  if (!opened) {
    throw new ApiCallError({
      code: "OPENER_ERROR",
      message: "The browser blocked the new tab. Allow pop-ups and try again.",
      diagnosticsId: "web-open",
    });
  }
  try {
    opened.opener = null;
  } catch {
    // Cross origin windows may refuse the assignment. The tab is open.
  }
}

export async function mediaPlaybackOpen(
  serverId: string,
  itemId: string,
): Promise<PlayerSourceOpenResult> {
  if (!hasBackend()) {
    const server = demoMediaServerList().find((entry) => entry.id === serverId);
    const baseUrl = server?.baseUrl ?? "http://127.0.0.1:8096";
    const url =
      server?.kind === "plex"
        ? plexWebItemUrl(baseUrl, server.userId, itemId)
        : jellyfinWebItemUrl(baseUrl, itemId);
    const opened = window.open(url, "_blank", "noopener,noreferrer");
    if (!opened) {
      throw new ApiCallError({
        code: "OPENER_ERROR",
        message: "The browser blocked the new tab. Allow pop-ups and try again.",
        diagnosticsId: "browser-preview",
      });
    }
    return { url, displayHost: new URL(url).hostname };
  }
  const result = await call<PlayerSourceOpenResult>("media_playback_open", {
    serverId,
    itemId,
  });
  // The desktop backend opens the item page itself. The web backend returns
  // the validated URL and the browser opens it here.
  if (isWebBackend()) openExternalUrl(result.url);
  return result;
}

export async function playerSourceOpen(
  titleId: string,
): Promise<PlayerSourceOpenResult> {
  const jellyfin = parseJellyfinItemId(titleId);
  if (jellyfin) return mediaPlaybackOpen(jellyfin.serverId, jellyfin.itemId);
  const plex = parsePlexItemId(titleId);
  if (plex) return mediaPlaybackOpen(plex.serverId, plex.itemId);
  if (!hasBackend()) {
    const plan = builtinPlaybackPlan(titleId);
    if (!plan) {
      throw new ApiCallError({
        code: "PLAYBACK_REJECTED",
        message:
          "That title has no verified, built-in source that Marquee may play.",
        diagnosticsId: "browser-preview",
      });
    }
    const opened = window.open(plan.sourcePage, "_blank", "noopener,noreferrer");
    if (!opened) {
      throw new ApiCallError({
        code: "OPENER_ERROR",
        message: "The browser blocked the new tab. Allow pop-ups and try again.",
        diagnosticsId: "browser-preview",
      });
    }
    return {
      url: plan.sourcePage,
      displayHost: new URL(plan.sourcePage).hostname,
    };
  }
  const result = await call<PlayerSourceOpenResult>("player_source_open", { titleId });
  // The desktop backend opens the source page itself. The web backend
  // returns the validated token-free URL and the browser opens it here.
  if (isWebBackend()) openExternalUrl(result.url);
  return result;
}

export async function settingsGet(): Promise<AppSettings> {
  if (!hasBackend()) return demoSettings();
  return call<AppSettings>("settings_get", {});
}

export async function settingsUpdate(patch: SettingsPatch): Promise<AppSettings> {
  if (!hasBackend()) {
    demoAppSettings = { ...demoAppSettings, ...patch };
    return demoSettings();
  }
  return call<AppSettings>("settings_update", { patch });
}

export async function updateFeedProbe(): Promise<UpdateFeedProbe> {
  return call<UpdateFeedProbe>("update_feed_probe", {});
}

export async function tmdbSetKey(key: string): Promise<TmdbKeyResult> {
  if (!hasBackend()) throw browserKeyError();
  return call<TmdbKeyResult>("tmdb_set_key", { key });
}

export async function tmdbTestKey(key?: string): Promise<TmdbTestResult> {
  if (!hasBackend()) throw browserKeyError();
  return call<TmdbTestResult>("tmdb_test_key", { key: key ?? null });
}

export async function tmdbClearKey(): Promise<TmdbKeyResult> {
  if (!hasBackend()) return { keyPresent: false, keyKind: "none", demoMode: true };
  return call<TmdbKeyResult>("tmdb_clear_key", {});
}

export async function mediaServerList(): Promise<MediaServerSummary[]> {
  if (!hasBackend()) return demoMediaServerList();
  return call<MediaServerSummary[]>("media_server_list", {});
}

export async function mediaServerAdd(
  input: MediaServerAddInput,
): Promise<MediaServerSummary> {
  if (!hasBackend()) return demoMediaServerAdd(input);
  return call<MediaServerSummary>("media_server_add", { input });
}

function quickConnectPreviewError(): ApiCallError {
  return new ApiCallError({
    code: "MEDIA_SERVER_INVALID",
    message:
      "Quick Connect signs in through the desktop app. The browser preview uses sample data.",
    diagnosticsId: "browser-preview",
  });
}

export async function jellyfinQuickConnectStart(
  input: JellyfinQuickConnectStartInput,
): Promise<JellyfinQuickConnectStart> {
  if (!hasBackend()) throw quickConnectPreviewError();
  return call<JellyfinQuickConnectStart>("jellyfin_quick_connect_start", { input });
}

export async function jellyfinQuickConnectPoll(
  handle: string,
): Promise<JellyfinQuickConnectPoll> {
  if (!hasBackend()) throw quickConnectPreviewError();
  return call<JellyfinQuickConnectPoll>("jellyfin_quick_connect_poll", { handle });
}

export async function jellyfinQuickConnectCancel(handle: string): Promise<void> {
  if (!hasBackend()) throw quickConnectPreviewError();
  await call<void>("jellyfin_quick_connect_cancel", { handle });
}

export async function plexPinStart(): Promise<PlexPinStart> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_INVALID",
      message:
        "Plex sign-in is available in the desktop app. The browser preview uses sample data.",
      diagnosticsId: "browser-preview",
    });
  }
  return call<PlexPinStart>("plex_pin_start", {});
}

export async function plexPinComplete(
  pinId: string,
  allowPrivateNetwork: boolean,
): Promise<MediaServerSummary> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_INVALID",
      message:
        "Plex sign-in is available in the desktop app. The browser preview uses sample data.",
      diagnosticsId: "browser-preview",
    });
  }
  return call<MediaServerSummary>("plex_pin_complete", {
    pinId,
    allowPrivateNetwork,
  });
}

export async function plexOpenLink(): Promise<void> {
  if (!hasBackend()) {
    window.open("https://plex.tv/link", "_blank", "noopener,noreferrer");
    return;
  }
  const result = await call<MediaOpenLink>("plex_open_link", {});
  // The desktop backend opens the link itself. The web backend returns the
  // validated Plex link and the browser opens it here.
  if (isWebBackend()) openExternalUrl(result.url);
}

export async function mediaServerTest(serverId: string): Promise<MediaServerHealth> {
  if (!hasBackend()) return demoMediaServerHealth(serverId);
  return call<MediaServerHealth>("media_server_test", { serverId });
}

export async function mediaServerRemove(serverId: string): Promise<void> {
  if (!hasBackend()) {
    const server = demoMediaServerList().find((entry) => entry.id === serverId);
    if (server?.kind === "plex") {
      demoPlexState = "setup";
    } else if (server?.kind === "jellyfin") {
      demoJellyfinState = "setup";
    }
    return;
  }
  await call<void>("media_server_remove", { serverId });
}

export async function mediaServerOpen(
  serverId: string,
): Promise<MediaServerOpenResult> {
  if (!hasBackend()) {
    const server = demoMediaServerList().find((entry) => entry.id === serverId);
    if (!server) {
      throw new ApiCallError({
        code: "NOT_FOUND",
        message: "That media server is not connected.",
        diagnosticsId: "browser-preview",
      });
    }
    const base = server.baseUrl.replace(/\/+$/, "");
    const url = server.kind === "plex" ? `${base}/web/index.html` : `${base}/web/`;
    const opened = window.open(url, "_blank");
    if (!opened) {
      throw new ApiCallError({
        code: "OPENER_ERROR",
        message: "The browser blocked the new tab. Allow pop-ups and try again.",
        diagnosticsId: "browser-preview",
      });
    }
    try {
      opened.opener = null;
    } catch {
      // Cross origin windows may refuse the assignment. The tab is open.
    }
    return { displayHost: new URL(url).hostname };
  }
  const result = await call<MediaServerOpenResult>("media_server_open", { serverId });
  // The desktop backend opens the server page itself. The web backend
  // returns the validated token-free URL and the browser opens it here.
  if (isWebBackend() && result.url) openExternalUrl(result.url);
  return result;
}

export async function mediaServerBrowse(
  input: MediaServerBrowseInput,
): Promise<MediaItemPage> {
  if (!hasBackend()) return demoMediaServerBrowse(input);
  return call<MediaItemPage>("media_server_browse", { input });
}

/**
 * Saved media-server positions for the Continue watching rail. The server
 * scopes the rows to the caller's tenant; the browser preview has no saved
 * server positions, so it returns none and the catalogue entries stand alone.
 */
export async function mediaContinueList(
  input?: MediaContinueListInput,
): Promise<MediaContinueEntry[]> {
  if (!hasBackend()) return [];
  return call<MediaContinueEntry[]>("media_continue_list", {
    input: input ?? null,
  });
}

export async function extensionList(): Promise<ExtensionInfo[]> {
  if (!hasBackend()) {
    return [previewExtensionInfo(PREVIEW_EXTENSION_ID), previewExtensionInfo(PREVIEW_COMMUNITY_ID)];
  }
  return call<ExtensionInfo[]>("extension_list", {});
}

/**
 * Send raw package bytes to the bounded upload route. `.mqx` is capped at
 * 4 MB and an Aether pack at 5 MB by the server, and no filesystem path ever
 * leaves the browser. The route answers the same DTOs as the invoke commands.
 */
async function uploadExtensionBytes<T>(
  kind: "mqx" | "aether",
  bytes: Uint8Array,
): Promise<T> {
  let response: Response;
  try {
    response = await fetch(`/api/extensions/upload/${kind}`, {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: new Blob([bytes.slice()]),
    });
  } catch {
    throw new ApiCallError({
      code: "NETWORK_OFFLINE",
      message:
        "The server could not be reached. Check that Marquee Self-Hosted is running, then try again.",
      diagnosticsId: "extension-upload",
    });
  }
  const text = await response.text();
  let body: unknown = null;
  if (text.length > 0) {
    try {
      body = JSON.parse(text) as unknown;
    } catch {
      body = null;
    }
  }
  if (!response.ok) {
    if (isApiErrorEnvelope(body)) throw new ApiCallError(body);
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message: `The upload was refused with HTTP ${response.status}.`,
      diagnosticsId: "extension-upload",
    });
  }
  return body as T;
}

/**
 * Inspect an uploaded .mqx without running it. The bytes go to the bounded
 * upload route; a local path is never part of the request.
 */
export async function extensionInspect(data: Uint8Array): Promise<ExtensionInspect> {
  if (!hasBackend()) return previewCommunityInspection();
  return uploadExtensionBytes<ExtensionInspect>("mqx", data);
}

export async function extensionInstall(
  token: string,
  consent: boolean,
): Promise<ExtensionInfo> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "Installing a .mqx file runs in the desktop app. This preview does not read files or write the SQLite store.",
      diagnosticsId: "browser-preview",
    });
  }
  return call<ExtensionInfo>("extension_install", { token, consent });
}

export async function extensionRemove(extensionId: string): Promise<void> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_INVALID",
      message: "Removing a package runs in the desktop app.",
      diagnosticsId: "browser-preview",
    });
  }
  await call<void>("extension_remove", { extensionId });
}

export async function extensionToggle(
  extensionId: string,
  enabled: boolean,
): Promise<ExtensionInfo> {
  if (!hasBackend()) {
    if (extensionId !== PREVIEW_EXTENSION_ID && extensionId !== PREVIEW_COMMUNITY_ID) {
      throw previewExtensionError("That extension is not installed in this preview.");
    }
    previewExtensionEnabled[extensionId] = enabled;
    return previewExtensionInfo(extensionId);
  }
  return call<ExtensionInfo>("extension_toggle", { extensionId, enabled });
}

export async function extensionHealth(extensionId: string): Promise<ExtensionHealth> {
  if (!hasBackend()) {
    if (extensionId !== PREVIEW_EXTENSION_ID && extensionId !== PREVIEW_COMMUNITY_ID) {
      throw previewExtensionError("That extension is not installed in this preview.");
    }
    const health: ExtensionHealth = {
      extensionId,
      ok: true,
      checkedAt: Math.floor(Date.now() / 1000),
      durationMs: 14,
      message: "Bridge loaded. All declared operations are present.",
    };
    previewExtensionHealth[extensionId] = health;
    previewExtensionLog(extensionId, "info", "health.check passed in 14 ms.");
    return health;
  }
  return call<ExtensionHealth>("extension_health", { extensionId });
}

export async function extensionRun(
  extensionId: string,
  op: ExtensionOp,
  args?: Record<string, unknown> | null,
): Promise<ExtensionRunResult> {
  if (!hasBackend()) {
    if (extensionId !== PREVIEW_EXTENSION_ID && extensionId !== PREVIEW_COMMUNITY_ID) {
      throw previewExtensionError("That extension is not installed in this preview.");
    }
    return previewExtensionRun(extensionId, op, args);
  }
  return call<ExtensionRunResult>("extension_run", {
    extensionId,
    op,
    args: args ?? null,
  });
}

export async function extensionOpen(
  extensionId: string,
  externalUrl: string,
): Promise<PlayerSourceOpenResult> {
  const trimmed = externalUrl.trim();
  if (!hasBackend()) {
    const opened = window.open(trimmed, "_blank", "noopener,noreferrer");
    if (!opened) {
      throw new ApiCallError({
        code: "OPENER_ERROR",
        message: "The browser blocked the new tab. Allow pop-ups and try again.",
        diagnosticsId: "browser-preview",
      });
    }
    try {
      opened.opener = null;
    } catch {
      // Cross origin windows may refuse the assignment. The tab is open.
    }
    let displayHost = "the extension service";
    try {
      displayHost = new URL(trimmed).hostname;
    } catch {
      // Keep the fallback host when the URL cannot parse here. Rust validates.
    }
    return { url: trimmed, displayHost };
  }
  return call<PlayerSourceOpenResult>("extension_open", {
    extensionId,
    externalUrl: trimmed,
  });
}

/**
 * Web-mode source-link open by index. Only the web backend is called here:
 * on desktop the Tauri command above keeps its URL shape, and the pstream
 * helper branches to this function only when `isWebBackend()` holds. The
 * web backend returns the validated token-free URL and the browser opens
 * it here, under the same guard as `media_server_open`.
 */
export async function extensionOpenLink(
  input: ExtensionOpenLinkInput,
): Promise<PlayerSourceOpenResult> {
  const imdbId = input.imdbId?.trim();
  const result = await call<PlayerSourceOpenResult>("extension_open", {
    input: {
      extensionId: input.extensionId,
      tmdbId: input.tmdbId,
      type: input.type,
      season: input.type === "series" ? (input.season ?? null) : null,
      episode: input.type === "series" ? (input.episode ?? null) : null,
      imdbId: imdbId && imdbId.length > 0 ? imdbId : null,
      embedIndex: input.embedIndex,
    },
  });
  if (isWebBackend()) openExternalUrl(result.url);
  return result;
}

export async function extensionLogs(
  extensionId: string,
  limit = 50,
): Promise<ExtensionLogEntry[]> {
  if (!hasBackend()) {
    if (extensionId !== PREVIEW_EXTENSION_ID && extensionId !== PREVIEW_COMMUNITY_ID) {
      throw previewExtensionError("That extension is not installed in this preview.");
    }
    return (previewExtensionLogs[extensionId] ?? []).slice(0, limit);
  }
  return call<ExtensionLogEntry[]>("extension_logs", { extensionId, limit });
}

export async function extensionRunPstream(
  extensionId: string,
  input: ExtensionPstreamInput,
): Promise<ExtensionRunResult> {
  const args: Record<string, unknown> = {
    tmdbId: input.tmdbId,
    type: input.type,
  };
  if (input.type === "series") {
    args.season = input.season ?? 0;
    args.episode = input.episode ?? 1;
  }
  if (input.imdbId && input.imdbId.trim().length > 0) {
    args.imdbId = input.imdbId.trim();
  }
  return extensionRun(extensionId, "pstream.resolve", args);
}

export async function aetherPackImport(source: string): Promise<AetherImportResult> {
  const trimmed = source.trim();
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "Aether pack import runs in the desktop app. This preview does not fetch pack URLs or write the SQLite store.",
      diagnosticsId: "browser-preview",
    });
  }
  if (trimmed.length === 0) {
    throw new ApiCallError({
      code: "VALIDATION",
      message: "Enter an Aether pack URL or choose a pack JSON file.",
      diagnosticsId: "aether-import",
    });
  }
  return call<AetherImportResult>("aether_pack_import", { source: trimmed });
}

/**
 * Import an Aether pack from uploaded JSON bytes through the bounded upload
 * route. The browser sends bytes, never a path. The server installs the
 * entries disabled by default and only the install owner may import.
 */
export async function aetherPackUpload(bytes: Uint8Array): Promise<AetherImportResult> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "Aether pack import runs in the desktop app. This preview does not fetch pack URLs or write the SQLite store.",
      diagnosticsId: "browser-preview",
    });
  }
  return uploadExtensionBytes<AetherImportResult>("aether", bytes);
}

export async function forkRegistryPreview(source: string): Promise<ForkRegistryPreview> {
  const trimmed = source.trim();
  if (!hasBackend()) {
    return previewForkRegistry();
  }
  if (trimmed.length === 0) {
    throw new ApiCallError({
      code: "VALIDATION",
      message: "Enter a fork registry URL.",
      diagnosticsId: "fork-registry",
    });
  }
  return call<ForkRegistryPreview>("fork_registry_preview", { source: trimmed });
}

export async function forkRegistryImport(source: string): Promise<AetherImportResult> {
  const trimmed = source.trim();
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "Fork registry import runs in the desktop app. This preview does not fetch registries or write the SQLite store.",
      diagnosticsId: "browser-preview",
    });
  }
  if (trimmed.length === 0) {
    throw new ApiCallError({
      code: "VALIDATION",
      message: "Enter a fork registry URL.",
      diagnosticsId: "fork-registry",
    });
  }
  return call<AetherImportResult>("fork_registry_import", { source: trimmed });
}

export async function cloudstreamPreview(source: string): Promise<CloudstreamPreview> {
  const trimmed = source.trim();
  if (!hasBackend()) {
    return previewCloudstream();
  }
  if (trimmed.length === 0) {
    throw new ApiCallError({
      code: "VALIDATION",
      message: "Enter a plugins list URL.",
      diagnosticsId: "cloudstream",
    });
  }
  return call<CloudstreamPreview>("cloudstream_preview", { source: trimmed });
}

export async function cloudstreamImport(
  source: string,
  consent: boolean,
): Promise<AetherImportResult> {
  const trimmed = source.trim();
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "CloudStream import runs in the desktop app. This preview lists sample rows and writes nothing.",
      diagnosticsId: "browser-preview",
    });
  }
  if (trimmed.length === 0) {
    throw new ApiCallError({
      code: "VALIDATION",
      message: "Enter a plugins list URL.",
      diagnosticsId: "cloudstream",
    });
  }
  if (!consent) {
    throw new ApiCallError({
      code: "EXT_CONSENT_REQUIRED",
      message: "Import needs explicit consent. Review the preview and check the consent box.",
      diagnosticsId: "cloudstream",
    });
  }
  return call<AetherImportResult>("cloudstream_import", { source: trimmed, consent });
}

function previewCloudstream(): CloudstreamPreview {
  return {
    registry: "raw.githubusercontent.com/recloudstream/extensions",
    sourceUrl: "https://raw.githubusercontent.com/recloudstream/extensions/builds/plugins.json",
    version: "1.0.0",
    entries: [
      {
        id: "app.marquee.cloudstream-dailymotion",
        name: "DailymotionProvider",
        version: "4.0.0",
        kind: "source",
        hosts: ["https://www.dailymotion.com"],
        legalKind: "official-free",
        installable: true,
        generated: true,
        note: "Official free. Opens official pages. No DRM playback.",
      },
      {
        id: "app.marquee.cloudstream-internetarchive",
        name: "InternetArchiveProvider",
        version: "1.0.0",
        kind: "source",
        hosts: ["https://archive.org"],
        legalKind: "public-domain",
        installable: true,
        generated: true,
        note: "Public domain. Streams resolve inside archive.org origins.",
      },
      {
        id: "app.marquee.cloudstream-invidious",
        name: "InvidiousProvider",
        version: "9.0.0",
        kind: "unsupported",
        hosts: [],
        legalKind: "unknown",
        installable: false,
        generated: false,
        note: "No fixed official host. Instances vary, so nothing was invented.",
      },
      {
        id: "app.marquee.cloudstream-twitch",
        name: "TwitchProvider",
        version: "2.0.0",
        kind: "source",
        hosts: ["https://www.twitch.tv"],
        legalKind: "official-free",
        installable: true,
        generated: true,
        note: "Official free. Opens official pages. No DRM playback.",
      },
      {
        id: "app.marquee.cloudstream-youtube",
        name: "YoutubeProvider",
        version: "1.0.0",
        kind: "source",
        hosts: ["https://www.youtube.com"],
        legalKind: "official-free",
        installable: true,
        generated: true,
        note: "Official free. Opens official pages. No DRM playback.",
      },
    ],
    dropped: 1,
    warnings: ["dropped plugin row 3: No fixed official host. Instances vary, so nothing was invented."],
  };
}

function previewForkRegistry(): ForkRegistryPreview {
  return {
    registry: "github.com/example/providers-fork@main",
    sourceUrl: "https://raw.githubusercontent.com/example/providers-fork/main/src/all.ts",
    version: "1.0.0",
    sources: [
      {
        id: "app.marquee.fork-example",
        name: "Example Source",
        version: "1.0.0",
        kind: "source",
        hosts: ["https://media.example.com"],
        meta: { fourK: true, dualAudio: false, subtitles: true, ads: false },
        installable: true,
        generated: true,
        note: "Generated bridge code. Review hosts before enabling.",
      },
      {
        id: "app.marquee.fork-embed",
        name: "Example Embed",
        version: "1.0.0",
        kind: "embed",
        hosts: [],
        meta: null,
        installable: false,
        generated: false,
        note: "Needs review: missing hosts. No hosts were invented.",
      },
    ],
    dropped: 1,
    warnings: ["dropped fork source app.marquee.fork-embed: Needs review: missing hosts."],
  };
}

function extensionPlanPayload(input: ExtensionPlanInput): Record<string, unknown> {
  return {
    extensionId: input.extensionId,
    tmdbId: input.tmdbId,
    type: input.type,
    season: input.season ?? null,
    episode: input.episode ?? null,
    streamIndex: input.streamIndex,
    embedIndex: input.embedIndex ?? null,
    startPositionSec: input.startPositionSec ?? null,
  };
}

export async function extensionPlan(input: ExtensionPlanInput): Promise<PlaybackPlan> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "PLAYBACK_REJECTED",
      message: "P-Stream playback runs in the desktop app. This preview keeps a desktop only note.",
      diagnosticsId: "browser-preview",
    });
  }
  return sameOriginPlan(
    await call<PlaybackPlan>("extension_plan", {
      input: extensionPlanPayload(input),
    }),
  );
}

/**
 * Ask whether a failed source is behind a real browser challenge. Rust
 * resolves the stream again, asks it once, then confirms the challenge options
 * are in the page body. The signed URL stays in Rust and the handle is opaque.
 */
export async function browserCheckProbe(
  input: ExtensionPlanInput,
): Promise<BrowserCheckProbe> {
  if (!hasBackend()) {
    const mode = previewChallengeMode();
    if (!mode) return { handle: "", required: false, sourceName: "CNO" };
    return { handle: `preview-${mode}`, required: true, sourceName: "CNO" };
  }
  return call<BrowserCheckProbe>("browser_check_probe", {
    input: extensionPlanPayload(input),
  });
}

/**
 * Open the check. On desktop this opens the source page's own path on the
 * check host in an InPrivate popup. On the web it returns `pageUrl`, the
 * same page computed server side, for the person to open themselves.
 */
export async function browserCheckOpen(
  handle: string,
): Promise<BrowserCheckStatus> {
  if (!hasBackend()) {
    if (previewChallengeMode() === "openFail") return { state: "failed" };
    previewChallengeOpenedAt = Date.now();
    return { state: "waiting", pageUrl: "https://example.com/" };
  }
  return call<BrowserCheckStatus>("browser_check_open", { handle });
}

/**
 * Poll once. On desktop a solved check returns the loopback stream to
 * retry. On the web, pass the one scoped `cf_clearance` cookie the person
 * copied from their own browser: the server verifies it against the
 * source through the same-origin entry and only then reports solved. The
 * cookie crosses only this one call and is never part of a response.
 */
export async function browserCheckPoll(
  handle: string,
  cookie?: string,
): Promise<BrowserCheckStatus> {
  if (!hasBackend()) {
    const mode = previewChallengeMode() ?? "success";
    const elapsed = Date.now() - previewChallengeOpenedAt;
    if (mode === "timeout" && elapsed >= 8000) return { state: "timedOut" };
    if (mode === "success" && (elapsed >= 4000 || (cookie?.trim() ?? "") !== "")) {
      previewChallengeDone = true;
      return {
        state: "solved",
        streamUrl: previewChallengeStreamUrl(),
        kind: "hls",
      };
    }
    return { state: "waiting" };
  }
  return call<BrowserCheckStatus>(
    "browser_check_poll",
    cookie?.trim()
      ? { handle, cookie: cookie.trim() }
      : { handle },
  );
}

/** Cancel a check: the popup closes and the host's memory cookie clears. */
export async function browserCheckCancel(
  handle: string,
): Promise<BrowserCheckStatus> {
  if (!hasBackend()) return { state: "cancelled" };
  return call<BrowserCheckStatus>("browser_check_cancel", { handle });
}

/** Ids only. Rust re-resolves and probes every row; no URL crosses the bridge. */
export async function extensionVerify(
  input: ExtensionVerifyInput,
): Promise<ExtensionVerifyResult> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "PLAYBACK_REJECTED",
      message: "Source verification runs in the desktop app. This preview keeps a desktop only note.",
      diagnosticsId: "browser-preview",
    });
  }
  return call<ExtensionVerifyResult>("extension_verify", {
    input: {
      extensionId: input.extensionId,
      tmdbId: input.tmdbId,
      type: input.type,
      season: input.season ?? null,
      episode: input.episode ?? null,
      imdbId: input.imdbId ?? null,
    },
  });
}

export async function extensionProgressSet(
  input: ExtensionProgressInput,
): Promise<ProgressSummary> {
  if (!hasBackend()) {
    const durationSec = Math.max(0, input.durationSec);
    const positionSec =
      durationSec > 0
        ? Math.min(Math.max(0, input.positionSec), durationSec)
        : Math.max(0, input.positionSec);
    return {
      episodeId: null,
      season: null,
      episode: null,
      positionSec,
      durationSec,
      percent: durationSec > 0 ? Math.round((positionSec / durationSec) * 100) : 0,
      updatedAt: Math.floor(Date.now() / 1000),
    };
  }
  return call<ProgressSummary>("extension_progress", {
    input: {
      extensionId: input.extensionId,
      tmdbId: input.tmdbId,
      type: input.type,
      season: input.season ?? null,
      episode: input.episode ?? null,
      event: input.event,
      positionSec: input.positionSec,
      durationSec: input.durationSec,
      paused: input.paused ?? false,
    },
  });
}

let pendingPstreamSelection: PstreamPendingSelection | null = null;

export function setPendingPstreamSelection(selection: PstreamPendingSelection): void {
  pendingPstreamSelection = selection;
}

export function takePendingPstreamSelection(): PstreamPendingSelection | null {
  const next = pendingPstreamSelection;
  pendingPstreamSelection = null;
  return next;
}

export function peekPendingPstreamSelection(): PstreamPendingSelection | null {
  return pendingPstreamSelection;
}

function stremioPreviewError(message: string): ApiCallError {
  return new ApiCallError({
    code: "EXT_INVALID",
    message,
    diagnosticsId: "browser-preview",
  });
}

export async function stremioAddonAdd(manifestUrl: string): Promise<StremioAddonInfo> {
  if (!hasBackend()) {
    throw new ApiCallError({
      code: "EXT_PACKAGE_INVALID",
      message:
        "Adding a Stremio addon runs in the desktop app. This preview does not fetch manifests or write the SQLite store.",
      diagnosticsId: "browser-preview",
    });
  }
  return call<StremioAddonInfo>("stremio_addon_add", { manifestUrl });
}

export async function stremioAddonList(): Promise<StremioAddonInfo[]> {
  if (!hasBackend()) {
    return [previewStremioInfo(PREVIEW_STREMIO_ID)];
  }
  return call<StremioAddonInfo[]>("stremio_addon_list", {});
}

export async function stremioAddonRemove(addonId: string): Promise<void> {
  if (!hasBackend()) {
    throw stremioPreviewError("Removing an addon runs in the desktop app.");
  }
  await call<void>("stremio_addon_remove", { addonId });
}

export async function stremioAddonToggle(
  addonId: string,
  enabled: boolean,
): Promise<StremioAddonInfo> {
  if (!hasBackend()) {
    if (addonId !== PREVIEW_STREMIO_ID) {
      throw stremioPreviewError("That addon is not installed in this preview.");
    }
    previewStremioEnabled[addonId] = enabled;
    return previewStremioInfo(addonId);
  }
  return call<StremioAddonInfo>("stremio_addon_toggle", { addonId, enabled });
}

export async function stremioAddonStreams(
  input: StremioStreamsInput,
): Promise<StremioStreamsResult> {
  if (!hasBackend()) {
    return previewStremioStreams();
  }
  return call<StremioStreamsResult>("stremio_addon_streams", {
    input: {
      titleId: input.titleId,
      season: input.season ?? null,
      episode: input.episode ?? null,
    },
  });
}

export async function stremioAddonHealth(addonId: string): Promise<StremioAddonHealth> {
  if (!hasBackend()) {
    if (addonId !== PREVIEW_STREMIO_ID) {
      throw stremioPreviewError("That addon is not installed in this preview.");
    }
    const health: StremioAddonHealth = {
      addonId,
      ok: true,
      checkedAt: Math.floor(Date.now() / 1000),
      durationMs: 18,
      message: "The preview manifest answered with valid JSON.",
    };
    previewStremioHealth[addonId] = health;
    return health;
  }
  return call<StremioAddonHealth>("stremio_addon_health", { addonId });
}

export interface StremioAddonPlanInput {
  addonId: string;
  videoId: string;
  streamIndex?: number | null;
  startPositionSec?: number | null;
}

export interface StremioAddonProgressInput {
  titleId: string;
  videoId: string;
  addonId: string;
  event: "playing" | "progress" | "stopped";
  positionSec: number;
  durationSec: number;
  paused?: boolean;
}

export interface StremioPendingSelection {
  addonId: string;
  videoId: string;
  streamIndex: number;
  titleId: string;
}

let pendingStremioSelection: StremioPendingSelection | null = null;

export function setPendingStremioSelection(selection: StremioPendingSelection): void {
  pendingStremioSelection = selection;
}

export function takePendingStremioSelection(): StremioPendingSelection | null {
  const next = pendingStremioSelection;
  pendingStremioSelection = null;
  return next;
}

export function peekPendingStremioSelection(): StremioPendingSelection | null {
  return pendingStremioSelection;
}

export async function stremioAddonOpen(
  addonId: string,
  externalUrl: string,
): Promise<PlayerSourceOpenResult> {
  const trimmed = externalUrl.trim();
  if (!hasBackend()) {
    const opened = window.open(trimmed, "_blank", "noopener,noreferrer");
    if (!opened) {
      throw new ApiCallError({
        code: "OPENER_ERROR",
        message: "The browser blocked the new tab. Allow pop-ups and try again.",
        diagnosticsId: "browser-preview",
      });
    }
    try {
      opened.opener = null;
    } catch {
      // Cross origin windows may refuse the assignment. The tab is open.
    }
    let displayHost = "the addon service";
    try {
      displayHost = new URL(trimmed).hostname;
    } catch {
      // Keep the fallback host when the URL cannot parse here. Rust validates.
    }
    return { url: trimmed, displayHost };
  }
  const result = await call<PlayerSourceOpenResult>("stremio_addon_open", {
    addonId,
    externalUrl: trimmed,
  });
  // The desktop backend opens the handoff link itself. The web backend
  // returns the validated token-free URL and the browser opens it here.
  if (isWebBackend()) openExternalUrl(result.url);
  return result;
}

export async function stremioAddonPlan(input: StremioAddonPlanInput): Promise<PlaybackPlan> {
  if (!hasBackend()) {
    const preview = previewStremioStreams();
    const playable = preview.streams.filter((item) => item.playable);
    const index = input.streamIndex ?? 0;
    const picked = playable[index] ?? playable[0];
    if (!picked || !picked.url) {
      throw new ApiCallError({
        code: "PLAYBACK_REJECTED",
        message: "The preview addon has no playable file for this title.",
        diagnosticsId: "browser-preview",
      });
    }
    const sample = builtinPlaybackPlan("builtin:sintel-trailer");
    if (!sample) {
      throw new ApiCallError({
        code: "PLAYBACK_REJECTED",
        message: "The preview playback sample is unavailable.",
        diagnosticsId: "browser-preview",
      });
    }
    const kind = picked.kind ?? "mp4";
    const variantId = `stremio-${index}`;
    return {
      ...sample,
      titleId: "tmdb:movie:550",
      title: "Preview Stremio title",
      year: 1999,
      url: picked.url,
      kind,
      variants: [
        {
          id: variantId,
          label: picked.name || kind.toUpperCase(),
          url: picked.url,
          kind,
          decoder: "web",
        },
      ],
      defaultVariantId: variantId,
      durationSec: sample.durationSec,
      subtitles: [],
      licenseLabel: `${picked.addonName} Preview stream`,
      licenseUrl: "",
      sourcePage: "https://addons.example.com/",
      sourceName: picked.addonId,
      playSessionId: undefined,
      itemId: preview.videoId,
      serverId: undefined,
      resumePositionSec: undefined,
      preview: true,
    };
  }
  return sameOriginPlan(
    await call<PlaybackPlan>("stremio_addon_plan", {
      input: {
        addonId: input.addonId,
        videoId: input.videoId,
        streamIndex: input.streamIndex ?? null,
        startPositionSec: input.startPositionSec ?? null,
      },
    }),
  );
}

export async function stremioAddonProgressSet(
  input: StremioAddonProgressInput,
): Promise<ProgressSummary> {
  if (!hasBackend()) {
    const durationSec = Math.max(0, input.durationSec);
    const positionSec =
      durationSec > 0
        ? Math.min(Math.max(0, input.positionSec), durationSec)
        : Math.max(0, input.positionSec);
    return {
      episodeId: null,
      season: null,
      episode: null,
      positionSec,
      durationSec,
      percent: durationSec > 0 ? Math.round((positionSec / durationSec) * 100) : 0,
      updatedAt: Math.floor(Date.now() / 1000),
    };
  }
  return call<ProgressSummary>("stremio_addon_progress_set", {
    input: {
      titleId: input.titleId,
      videoId: input.videoId,
      addonId: input.addonId,
      event: input.event,
      positionSec: input.positionSec,
      durationSec: input.durationSec,
      paused: input.paused ?? false,
    },
  });
}

export function describeApiError(error: unknown): string {
  if (error instanceof ApiCallError) {
    const retry =
      error.retryAfterSec !== undefined
        ? ` Try again in ${error.retryAfterSec} seconds.`
        : "";
    return `${error.message}${retry}`;
  }
  if (error instanceof Error && error.message.length > 0) {
    return error.message;
  }
  return "The request could not finish. Try again.";
}

export function apiErrorCode(error: unknown): ApiErrorCode | null {
  return error instanceof ApiCallError ? error.code : null;
}

export function isOfflineError(error: unknown): boolean {
  return apiErrorCode(error) === "NETWORK_OFFLINE";
}

export function toCatalogueTitle(title: ApiTitleSummary): CatalogueTitle {
  const providers = title.providers.filter(isProviderId);
  const availability = title.availability.filter(isKnownAvailability);
  return {
    ...title,
    providers,
    availability,
  };
}

export function toCatalogueDetail(detail: ApiTitleDetail): CatalogueDetail {
  return {
    ...toCatalogueTitle(detail),
    originalTitle: detail.originalTitle,
    tagline: detail.tagline,
    seasons: detail.seasons,
    credits: detail.credits,
    videos: detail.videos,
    externalIds: detail.externalIds,
    offers: detail.offers,
    recommendations: detail.recommendations.map(toCatalogueTitle),
    library: detail.library ? toCatalogueLibraryEntry(detail.library) : null,
    nextUp: detail.nextUp,
    stale: detail.stale,
    lastCheckedAt: detail.lastCheckedAt,
    demo: detail.demo,
  };
}

export function toCatalogueLibraryEntry(entry: ApiLibraryEntry): CatalogueLibraryEntry {
  return {
    ...entry,
    title: entry.title ? toCatalogueTitle(entry.title) : undefined,
  };
}

export function toCatalogueHistoryEntry(entry: ApiHistoryEntry): CatalogueHistoryEntry {
  return {
    ...entry,
    title: toCatalogueTitle(entry.title),
  };
}

export function toCatalogueContinueEntry(
  entry: ApiContinueEntry,
): CatalogueContinueEntry {
  return {
    ...entry,
    title: toCatalogueTitle(entry.title),
  };
}

export function toCatalogueCalendarEntry(
  entry: ApiCalendarEntry,
): CatalogueCalendarEntry {
  return {
    ...entry,
    title: toCatalogueTitle(entry.title),
  };
}

export function toCatalogueProvider(provider: ApiProvider): Provider | null {
  if (!isProviderId(provider.slug)) return null;
  const id = provider.slug;
  const logo =
    provider.logoUrl ??
    (provider.logoPath
      ? providerLogoUrl(provider.logoPath)
      : id === "jellyfin"
        ? jellyfinLogo
        : id === "plex"
          ? plexLogo
          : "");
  return {
    id,
    name: provider.name,
    shortName: provider.name,
    logo,
    local: provider.local,
    brandColor: BRAND_COLORS[id],
  };
}

/**
 * In web mode a loopback proxy URL inside a playback plan cannot point at
 * the viewer's own device, so it becomes a same-origin path on the server
 * origin. The media proxy route itself is server work; this only fixes the
 * base origin so a plan never sends the browser to 127.0.0.1.
 */
function sameOriginPlan<T extends PlaybackPlan>(plan: T): T {
  if (typeof window === "undefined" || !isWebBackend()) return plan;
  const rewrite = (raw: string): string => {
    try {
      const parsed = new URL(raw);
      const host = parsed.hostname.toLowerCase();
      if (host !== "127.0.0.1" && host !== "localhost" && host !== "::1") {
        return raw;
      }
      return `${window.location.origin}${parsed.pathname}${parsed.search}${parsed.hash}`;
    } catch {
      return raw;
    }
  };
  return {
    ...plan,
    url: rewrite(plan.url),
    variants: plan.variants.map((variant) => ({
      ...variant,
      url: rewrite(variant.url),
    })),
    subtitles: plan.subtitles.map((subtitle) => ({
      ...subtitle,
      url: rewrite(subtitle.url),
    })),
  };
}

async function call<T>(command: string, args: Record<string, unknown>): Promise<T> {
  try {
    return await invokeCommand<T>(command, args);
  } catch (error) {
    throw normalizeError(error);
  }
}

async function withDemo<T>(runner: () => Promise<T>, fallback: () => T): Promise<T> {
  if (demoCatalogueOverride || !hasBackend()) return fallback();
  try {
    return await runner();
  } catch (error) {
    if (error instanceof ApiCallError && error.code === "NO_TMDB_KEY") {
      return fallback();
    }
    throw error;
  }
}

function normalizeError(error: unknown): ApiCallError {
  if (error instanceof ApiCallError) return error;
  if (isApiErrorEnvelope(error)) return new ApiCallError(error);
  return new ApiCallError({
    code: "INTERNAL",
    message:
      typeof error === "string" && error.length > 0
        ? error
        : "The command failed. See the diagnostics log for details.",
    diagnosticsId: "ipc-unknown",
  });
}

function isApiErrorEnvelope(value: unknown): value is ApiErrorEnvelope {
  if (typeof value !== "object" || value === null) return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.code === "string" &&
    typeof record.message === "string" &&
    typeof record.diagnosticsId === "string"
  );
}

function previewAppInfo(): AppInfo {
  return {
    name: "Marquee",
    version: __APP_VERSION__,
    platform: "browser preview",
    arch: "web",
    demo: true,
    schemaVersion: 0,
    tmdbKeyPresent: false,
  };
}

function browserKeyError(): ApiCallError {
  return new ApiCallError({
    code: "VALIDATION",
    message: "TMDB keys are stored by the desktop app. This browser preview uses demo data.",
    diagnosticsId: "browser-preview",
  });
}

let demoAppSettings: AppSettings = {
  region: "US",
  language: "en-US",
  theme: "dark",
  defaultQuality: "auto",
  onboardingComplete: false,
  subscribedProviders: demoProfile.subscribed,
  localServers: demoProfile.localConnected,
};

function demoSettings(): AppSettings {
  return { ...demoAppSettings };
}

function demoBootstrap(): Bootstrap {
  const settings = demoSettings();
  return {
    appVersion: __APP_VERSION__,
    schemaVersion: 0,
    demoMode: true,
    region: settings.region,
    language: settings.language,
    theme: settings.theme,
    onboardingComplete: settings.onboardingComplete,
    settings,
    tmdbKeyPresent: false,
    tmdbKeyKind: "none",
    providers: demoApiProviders(),
    sources: {
      tmdbEnabled: false,
      subscribedProviders: settings.subscribedProviders,
      localServers: settings.localServers,
    },
    mediaServers: demoMediaServerList(),
  };
}

export function demoMediaServerList(): MediaServerSummary[] {
  const servers: MediaServerSummary[] = [];
  if (demoJellyfinState !== "setup") {
    servers.push({
      id: DEMO_JELLYFIN_SERVER_ID,
      kind: "jellyfin",
      name: "Living Room Jellyfin",
      baseUrl: "http://127.0.0.1:8096",
      userId: "demo-user",
      userName: "alex",
      version: "10.10.7",
      movieLibraries: 1,
      showLibraries: 1,
      createdAt: DEMO_NOW - 86_400,
      lastSeenAt: DEMO_NOW - 120,
      tokenPresent: true,
    });
  }
  if (demoPlexState !== "setup") {
    servers.push({
      id: DEMO_PLEX_SERVER_ID,
      kind: "plex",
      name: "Living Room Plex",
      baseUrl: "http://127.0.0.1:32400",
      userId: "demo-plex-machine",
      userName: null,
      version: "1.41.4",
      movieLibraries: 1,
      showLibraries: 1,
      createdAt: DEMO_NOW - 172_800,
      lastSeenAt: DEMO_NOW - 240,
      tokenPresent: true,
    });
  }
  return servers;
}

function demoMediaServerAdd(input: MediaServerAddInput): MediaServerSummary {
  const kind: MediaServerKind = input.kind ?? "jellyfin";
  if (input.baseUrl.trim().length === 0) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_INVALID",
      message: `Enter the ${kind === "plex" ? "Plex" : "Jellyfin"} server address.`,
      diagnosticsId: "browser-preview",
    });
  }
  if (kind === "plex") {
    if (!input.token || input.token.trim().length === 0) {
      throw new ApiCallError({
        code: "MEDIA_SERVER_INVALID",
        message: "Enter the Plex token.",
        diagnosticsId: "browser-preview",
      });
    }
    demoPlexState = "connected";
    const server = demoMediaServerList().find((item) => item.kind === "plex");
    if (!server) throw new Error("The demo Plex server is unavailable.");
    return { ...server, name: input.name?.trim() || server.name };
  }
  if ((input.username ?? "").trim().length === 0 || (input.password ?? "").length === 0) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_INVALID",
      message: "Enter the Jellyfin username and password.",
      diagnosticsId: "browser-preview",
    });
  }
  demoJellyfinState = "connected";
  const server = demoMediaServerList().find((item) => item.kind === "jellyfin");
  if (!server) throw new Error("The demo server is unavailable.");
  return { ...server, name: input.name?.trim() || server.name };
}

function demoMediaServerHealth(serverId: string): MediaServerHealth {
  const server = demoMediaServerList().find((item) => item.id === serverId);
  if (!server) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_AUTH",
      message: "No media server token is stored. Connect the server again.",
      diagnosticsId: "browser-preview",
    });
  }
  return {
    serverId,
    kind: server.kind,
    ok: true,
    serverName: server.name,
    version: server.version ?? "",
    userName: server.userName ?? "",
    movieLibraries: server.movieLibraries,
    showLibraries: server.showLibraries,
    checkedAt: DEMO_NOW,
    message: `Preview only. No ${server.kind === "plex" ? "Plex" : "Jellyfin"} server was contacted.`,
  };
}

function demoMediaItem(
  title: Title,
  kind: MediaItem["kind"],
  parentId: string | null,
): MediaItem {
  const progress = demoProgress(title.id);
  return {
    id: `jellyfin:${DEMO_JELLYFIN_SERVER_ID}:demo-${title.id}`,
    serverId: DEMO_JELLYFIN_SERVER_ID,
    itemId: `demo-${title.id}`,
    kind,
    title: title.title,
    year: title.year,
    overview: title.synopsis,
    posterUrl: posterUrl(title.posterPath),
    backdropUrl: backdropUrl(title.backdropPath),
    runtimeSec: title.runtimeMin ? title.runtimeMin * 60 : null,
    parentId,
    seriesId: null,
    season: null,
    episode: null,
    playedPercent: progress?.percent ?? null,
    lastSyncedAt: DEMO_NOW,
  };
}

function demoLibraryViews(): MediaItem[] {
  return [
    {
      id: `jellyfin:${DEMO_JELLYFIN_SERVER_ID}:demo-view-movies`,
      serverId: DEMO_JELLYFIN_SERVER_ID,
      itemId: "demo-view-movies",
      kind: "view",
      title: "Movies",
      year: null,
      overview: "Films on the Living Room server.",
      posterUrl: null,
      backdropUrl: null,
      runtimeSec: null,
      parentId: null,
      seriesId: null,
      season: null,
      episode: null,
      playedPercent: null,
      lastSyncedAt: DEMO_NOW,
    },
    {
      id: `jellyfin:${DEMO_JELLYFIN_SERVER_ID}:demo-view-shows`,
      serverId: DEMO_JELLYFIN_SERVER_ID,
      itemId: "demo-view-shows",
      kind: "view",
      title: "Shows",
      year: null,
      overview: "Series and episodes on the Living Room server.",
      posterUrl: null,
      backdropUrl: null,
      runtimeSec: null,
      parentId: null,
      seriesId: null,
      season: null,
      episode: null,
      playedPercent: null,
      lastSyncedAt: DEMO_NOW,
    },
  ];
}

function demoMovieLibrary(): MediaItem[] {
  return [
    "dune-part-two",
    "oppenheimer",
    "mad-max-fury-road",
    "interstellar",
    "the-dark-knight",
    "blade-runner-2049",
    "the-matrix",
    "fight-club",
  ]
    .map((id) => titleById(id))
    .filter((title): title is Title => title !== undefined)
    .map((title) => demoMediaItem(title, "movie", "demo-view-movies"));
}

function demoSeriesLibrary(): MediaItem[] {
  return ["breaking-bad", "severance", "andor", "arcane"]
    .map((id) => titleById(id))
    .filter((title): title is Title => title !== undefined)
    .map((title) => demoMediaItem(title, "series", "demo-view-shows"));
}

function demoSeriesEpisodeItems(series: Title): MediaItem[] {
  if (series.id === "breaking-bad") {
    return breakingBadEpisodes
      .filter((episode) => episode.season === 5)
      .map((episode) => ({
        id: `jellyfin:${DEMO_JELLYFIN_SERVER_ID}:demo-bb-s${episode.season}e${episode.number}`,
        serverId: DEMO_JELLYFIN_SERVER_ID,
        itemId: `demo-bb-s${episode.season}e${episode.number}`,
        kind: "episode" as const,
        title: episode.title,
        year: 2013,
        overview: "A season five episode from the Living Room server.",
        posterUrl: null,
        backdropUrl: backdropUrl(series.backdropPath),
        runtimeSec: (episode.runtimeMin ?? 47) * 60,
        parentId: `demo-${series.id}`,
        seriesId: `demo-${series.id}`,
        season: episode.season,
        episode: episode.number,
        playedPercent: demoProfile.watchedEpisodes.includes(
          episodeKey(series.id, episode.season, episode.number),
        )
          ? 100
          : null,
        lastSyncedAt: DEMO_NOW,
      }));
  }
  const seed = upNextSeeds.find((item) => item.titleId === series.id);
  if (!seed) return [];
  return [
    {
      id: `jellyfin:${DEMO_JELLYFIN_SERVER_ID}:demo-${series.id}-s${seed.season}e${seed.number}`,
      serverId: DEMO_JELLYFIN_SERVER_ID,
      itemId: `demo-${series.id}-s${seed.season}e${seed.number}`,
      kind: "episode",
      title: seed.episodeTitle,
      year: series.year,
      overview: "",
      posterUrl: null,
      backdropUrl: backdropUrl(series.backdropPath),
      runtimeSec: (series.avgEpisodeMin ?? 45) * 60,
      parentId: `demo-${series.id}`,
      seriesId: `demo-${series.id}`,
      season: seed.season,
      episode: seed.number,
      playedPercent: null,
      lastSyncedAt: DEMO_NOW,
    },
  ];
}

function demoMediaServerBrowse(input: MediaServerBrowseInput): MediaItemPage {
  const server = demoMediaServerList().find((entry) => entry.id === input.serverId);
  if (!server) {
    throw new ApiCallError({
      code: "MEDIA_SERVER_AUTH",
      message: "No preview server matches that connection. Connect the server again.",
      diagnosticsId: "browser-preview",
    });
  }
  if (server.kind === "plex") return demoPlexBrowse(input, server);
  return demoJellyfinBrowse(input);
}

function demoJellyfinBrowse(input: MediaServerBrowseInput): MediaItemPage {
  const parentId = input.parentId ?? null;
  let parent: MediaItem | null = null;
  let items: MediaItem[] = [];

  if (parentId === null || parentId.length === 0) {
    items = demoLibraryViews();
  } else if (parentId === "demo-view-movies") {
    parent = demoLibraryViews()[0] ?? null;
    items = demoMovieLibrary();
  } else if (parentId === "demo-view-shows") {
    parent = demoLibraryViews()[1] ?? null;
    items = demoSeriesLibrary();
  } else {
    const match = /^demo-(.+)$/.exec(parentId);
    const title = match?.[1] ? titleById(match[1]) : undefined;
    if (title) {
      const kind = title.kind === "film" ? "movie" : "series";
      parent = demoMediaItem(title, kind, kind === "movie" ? "demo-view-movies" : "demo-view-shows");
      items = kind === "series" ? demoSeriesEpisodeItems(title) : [];
    }
  }

  if (demoJellyfinState === "empty" && parentId !== null) {
    items = [];
  }

  const query = input.query?.trim().toLowerCase() ?? "";
  if (query.length > 0) {
    items = items.filter((item) => item.title.toLowerCase().includes(query));
  }
  if (parentId === null || parentId.length === 0) {
    items = items.filter(
      (item) => item.kind === "view" && item.title.toLowerCase().includes(query),
    );
  }

  const page = Math.max(1, input.page ?? 1);
  const perPage = Math.max(1, input.perPage ?? 40);
  const start = (page - 1) * perPage;
  const sliced = items.slice(start, start + perPage);

  return {
    serverId: input.serverId,
    parentId,
    parent,
    items: sliced,
    page,
    hasNext: start + perPage < items.length,
    total: items.length,
    source: "Jellyfin",
    stale: false,
    fetchedAt: DEMO_NOW,
  };
}

const DEMO_PLEX_MOVIES = "1";
const DEMO_PLEX_SHOWS = "2";

function demoPlexView(key: string, title: string, libraryType: "movie" | "show"): MediaItem {
  return {
    id: `plex:${DEMO_PLEX_SERVER_ID}:${key}`,
    serverId: DEMO_PLEX_SERVER_ID,
    itemId: key,
    kind: "view",
    title,
    year: null,
    overview: null,
    posterUrl: null,
    backdropUrl: null,
    runtimeSec: null,
    parentId: null,
    seriesId: null,
    season: null,
    episode: null,
    playedPercent: null,
    libraryType,
    lastSyncedAt: DEMO_NOW,
  };
}

function demoPlexMovieKeys(): { id: string; key: string }[] {
  return [
    "dune-part-two",
    "oppenheimer",
    "mad-max-fury-road",
    "interstellar",
    "the-dark-knight",
    "blade-runner-2049",
    "the-matrix",
    "fight-club",
  ].map((id, index) => ({ id, key: String(1201 + index) }));
}

function demoPlexShowKeys(): { id: string; key: string }[] {
  return [
    "breaking-bad",
    "severance",
    "andor",
    "arcane",
  ].map((id, index) => ({ id, key: String(1301 + index) }));
}

function demoPlexItem(
  title: Title,
  kind: "movie" | "series",
  key: string,
): MediaItem {
  const progress = demoProgress(title.id);
  return {
    id: `plex:${DEMO_PLEX_SERVER_ID}:${key}`,
    serverId: DEMO_PLEX_SERVER_ID,
    itemId: key,
    kind,
    title: title.title,
    year: title.year,
    overview: title.synopsis,
    posterUrl: posterUrl(title.posterPath),
    backdropUrl: backdropUrl(title.backdropPath),
    runtimeSec: title.runtimeMin ? title.runtimeMin * 60 : null,
    parentId: kind === "movie" ? DEMO_PLEX_MOVIES : DEMO_PLEX_SHOWS,
    seriesId: null,
    season: null,
    episode: null,
    playedPercent: progress?.percent ?? null,
    lastSyncedAt: DEMO_NOW,
  };
}

function demoPlexMovieLibrary(): MediaItem[] {
  return demoPlexMovieKeys()
    .map(({ id, key }) => {
      const title = titleById(id);
      return title ? demoPlexItem(title, "movie", key) : null;
    })
    .filter((item): item is MediaItem => item !== null);
}

function demoPlexShowLibrary(): MediaItem[] {
  return demoPlexShowKeys()
    .map(({ id, key }) => {
      const title = titleById(id);
      return title ? demoPlexItem(title, "series", key) : null;
    })
    .filter((item): item is MediaItem => item !== null);
}

function demoPlexEpisodeItems(series: Title, showKey: string): MediaItem[] {
  const episodes =
    series.id === "breaking-bad"
      ? breakingBadEpisodes
          .filter((episode) => episode.season === 5)
          .map((episode) => ({
            season: episode.season,
            number: episode.number,
            title: episode.title,
            runtimeMin: episode.runtimeMin ?? 47,
            watched: demoProfile.watchedEpisodes.includes(
              episodeKey(series.id, episode.season, episode.number),
            ),
          }))
      : (() => {
          const seed = upNextSeeds.find((item) => item.titleId === series.id);
          if (!seed) return [];
          return [
            {
              season: seed.season,
              number: seed.number,
              title: seed.episodeTitle,
              runtimeMin: series.avgEpisodeMin ?? 45,
              watched: false,
            },
          ];
        })();
  return episodes.map((episode, index) => ({
    id: `plex:${DEMO_PLEX_SERVER_ID}:${showKey}-${episode.season}-${episode.number}`,
    serverId: DEMO_PLEX_SERVER_ID,
    itemId: `${showKey}-${episode.season}-${episode.number}`,
    kind: "episode",
    title: episode.title,
    year: series.year,
    overview: episode.watched ? "Watched on Plex." : "Ready on the Living Room Plex server.",
    posterUrl: null,
    backdropUrl: backdropUrl(series.backdropPath),
    runtimeSec: episode.runtimeMin * 60,
    parentId: `${showKey}-s${episode.season}`,
    seriesId: showKey,
    season: episode.season,
    episode: episode.number,
    playedPercent: episode.watched ? 100 : index === 0 ? 34 : null,
    lastSyncedAt: DEMO_NOW,
  }));
}

function demoPlexBrowse(
  input: MediaServerBrowseInput,
  server: MediaServerSummary,
): MediaItemPage {
  const parentId = input.parentId ?? null;
  const views = [
    demoPlexView(DEMO_PLEX_MOVIES, "Movies", "movie"),
    demoPlexView(DEMO_PLEX_SHOWS, "Shows", "show"),
  ];
  let parent: MediaItem | null = null;
  let items: MediaItem[] = [];
  let total = 0;

  if (parentId === null || parentId.length === 0) {
    items = views;
    total = items.length;
  } else if (parentId === DEMO_PLEX_MOVIES) {
    parent = views[0] ?? null;
    items = demoPlexMovieLibrary();
    total = items.length;
  } else if (parentId === DEMO_PLEX_SHOWS) {
    parent = views[1] ?? null;
    items = demoPlexShowLibrary();
    total = items.length;
  } else {
    const show = demoPlexShowKeys().find(({ key }) => key === parentId);
    const movie = demoPlexMovieKeys().find(({ key }) => key === parentId);
    if (show) {
      const title = titleById(show.id);
      if (title) {
        parent = demoPlexItem(title, "series", show.key);
        items = demoPlexEpisodeItems(title, show.key);
        total = items.length;
      }
    } else if (movie) {
      const title = titleById(movie.id);
      if (title) parent = demoPlexItem(title, "movie", movie.key);
    }
  }

  if (demoPlexState === "empty" && parentId !== null) {
    items = [];
    total = 0;
  }

  const page = Math.max(1, input.page ?? 1);
  const perPage = Math.max(1, input.perPage ?? 40);
  const start = (page - 1) * perPage;
  const sliced = items.slice(start, start + perPage);

  return {
    serverId: input.serverId,
    parentId,
    parent,
    items: sliced,
    page,
    hasNext: start + perPage < total,
    total,
    source: `Plex · ${server.name}`,
    stale: false,
    fetchedAt: DEMO_NOW,
  };
}

function findDemoJellyfinItem(
  serverId: string,
  itemId: string,
): MediaItem | null {
  for (const view of demoLibraryViews()) {
    const page = demoMediaServerBrowse({
      serverId,
      parentId: view.itemId,
      page: 1,
      perPage: 100,
    });
    const found = page.items.find((item) => item.itemId === itemId);
    if (found) return found;
    for (const item of page.items) {
      if (item.kind !== "series") continue;
      const episodes = demoMediaServerBrowse({
        serverId,
        parentId: item.itemId,
        page: 1,
        perPage: 100,
      });
      const episode = episodes.items.find((entry) => entry.itemId === itemId);
      if (episode) return episode;
    }
  }
  return null;
}

function findDemoPlexItem(
  serverId: string,
  itemId: string,
): MediaItem | null {
  const server = demoMediaServerList().find((entry) => entry.id === serverId);
  if (!server) return null;
  const views = demoPlexBrowse({ serverId, page: 1, perPage: 100 }, server);
  for (const view of views.items) {
    if (view.kind !== "view") continue;
    const page = demoMediaServerBrowse({
      serverId,
      parentId: view.itemId,
      page: 1,
      perPage: 100,
    });
    const found = page.items.find((item) => item.itemId === itemId);
    if (found) return found;
    for (const item of page.items) {
      if (item.kind !== "series") continue;
      const episodes = demoMediaServerBrowse({
        serverId,
        parentId: item.itemId,
        page: 1,
        perPage: 100,
      });
      const episode = episodes.items.find((entry) => entry.itemId === itemId);
      if (episode) return episode;
    }
  }
  return null;
}

function demoDefaultVariant(
  variants: PlaybackVariant[],
  quality: AppSettings["defaultQuality"],
): PlaybackVariant | undefined {
  if (variants.length === 0) return undefined;
  const cap =
    quality === "4k"
      ? Number.POSITIVE_INFINITY
      : quality === "auto"
        ? 1080
        : Number.parseInt(quality, 10);
  const atOrBelow = variants
    .filter((variant) => (variant.height ?? 0) > 0 && (variant.height ?? 0) <= cap)
    .sort(
      (left, right) =>
        (right.height ?? 0) - (left.height ?? 0) ||
        (right.bitrate ?? 0) - (left.bitrate ?? 0),
    );
  if (atOrBelow[0]) return atOrBelow[0];
  return [...variants]
    .filter((variant) => (variant.height ?? 0) > 0)
    .sort(
      (left, right) =>
        (left.height ?? 0) - (right.height ?? 0) ||
        (right.bitrate ?? 0) - (left.bitrate ?? 0),
    )[0] ?? variants[0];
}

/** A generated test pattern, not a Jellyfin server transcode. */
const DEMO_JELLYFIN_HLS_SAMPLE = "/preview/hls/plex-transcode.m3u8";

function demoJellyfinPlaybackPlan(
  serverId: string,
  itemId: string,
): PlaybackPlan {
  const server = demoMediaServerList().find((entry) => entry.id === serverId);
  const baseUrl = server?.baseUrl ?? "http://127.0.0.1:8096";
  const webUrl = jellyfinWebItemUrl(baseUrl, itemId);
  const item = findDemoJellyfinItem(serverId, itemId);
  const title = item?.title ?? "Jellyfin preview sample";
  const percent = item?.playedPercent ?? 0;
  const sample = builtinPlaybackPlan("builtin:sintel-trailer");
  if (!sample) {
    throw new ApiCallError({
      code: "MEDIA_PLAYBACK_FAILED",
      message: "The browser preview sample is unavailable.",
      diagnosticsId: "browser-preview",
    });
  }
  if (itemId.toLowerCase().includes("interstellar")) {
    return {
      ...sample,
      titleId: item?.id ?? `jellyfin:${serverId}:${itemId}`,
      title,
      year: item?.year ?? 0,
      url: DEMO_JELLYFIN_HLS_SAMPLE,
      kind: "hls",
      variants: [
        {
          id: "preview-h1080",
          label: "1080p 8 Mbps",
          url: DEMO_JELLYFIN_HLS_SAMPLE,
          kind: "hls",
          decoder: "web",
          height: 1080,
          bitrate: 8_000_000,
        },
        {
          id: "preview-h720",
          label: "720p 4 Mbps",
          url: DEMO_JELLYFIN_HLS_SAMPLE,
          kind: "hls",
          decoder: "web",
          height: 720,
          bitrate: 4_000_000,
        },
        {
          id: "preview-h480",
          label: "480p 1.5 Mbps",
          url: DEMO_JELLYFIN_HLS_SAMPLE,
          kind: "hls",
          decoder: "web",
          height: 480,
          bitrate: 1_500_000,
        },
      ],
      defaultVariantId: "preview-h1080",
      durationSec: 20,
      poster: item?.posterUrl ?? "",
      sourcePage: webUrl,
      sourceName: "Jellyfin transcode preview sample",
      licenseLabel: "Preview sample · generated test pattern, not your server",
      licenseUrl: "",
      playSessionId: "preview-jellyfin-transcode",
      itemId,
      serverId,
      resumePositionSec: percent > 4 && percent < 95 ? 6 : 0,
      preview: true,
    };
  }
  const variants: PlaybackVariant[] = [
    {
      id: "demo-1080",
      label: "1080p 8 Mbps",
      url: sample.url,
      kind: "mp4",
      decoder: "web",
      height: 1080,
      bitrate: 8_000_000,
    },
    {
      id: "demo-720",
      label: "720p 4 Mbps",
      url: sample.url,
      kind: "mp4",
      decoder: "web",
      height: 720,
      bitrate: 4_000_000,
    },
    {
      id: "demo-480",
      label: "480p 2 Mbps",
      url: sample.url,
      kind: "mp4",
      decoder: "web",
      height: 480,
      bitrate: 2_000_000,
    },
  ];
  const defaultVariant =
    demoDefaultVariant(variants, demoAppSettings.defaultQuality) ?? variants[0];
  return {
    ...sample,
    titleId: item?.id ?? `jellyfin:${serverId}:${itemId}`,
    title,
    year: item?.year ?? 0,
    url: defaultVariant?.url ?? sample.url,
    variants,
    defaultVariantId: defaultVariant?.id ?? "demo-1080",
    poster: item?.posterUrl ?? "",
    sourcePage: webUrl,
    sourceName: "Jellyfin preview sample",
    licenseLabel: "Preview sample · CC BY 3.0, not from your server",
    playSessionId: `demo-${itemId}`,
    itemId,
    serverId,
    resumePositionSec: 0,
    preview: true,
  };
}

/** A generated SMPTE test pattern, not a Plex transcode or a licensed clip. */
const DEMO_PLEX_HLS_SAMPLE = "/preview/hls/plex-transcode.m3u8";

function demoPlexPlaybackPlan(
  serverId: string,
  itemId: string,
): PlaybackPlan {
  const server = demoMediaServerList().find((entry) => entry.id === serverId);
  const baseUrl = server?.baseUrl ?? "http://127.0.0.1:32400";
  const machineId = server?.userId ?? "demo-plex-machine";
  const webUrl = plexWebItemUrl(baseUrl, machineId, itemId);
  const item = findDemoPlexItem(serverId, itemId);
  const title = item?.title ?? "Plex preview sample";
  const sample = builtinPlaybackPlan("builtin:sintel-trailer");
  if (!sample) {
    throw new ApiCallError({
      code: "MEDIA_PLAYBACK_FAILED",
      message: "The browser preview sample is unavailable.",
      diagnosticsId: "browser-preview",
    });
  }
  const percent = item?.playedPercent ?? 0;
  if (itemId === "1204" || title.toLowerCase().includes("interstellar")) {
    return {
      ...sample,
      titleId: item?.id ?? `plex:${serverId}:${itemId}`,
      title,
      year: item?.year ?? 0,
      url: DEMO_PLEX_HLS_SAMPLE,
      kind: "hls",
      variants: [
        {
          id: "transcoded",
          label: "Transcoded",
          url: DEMO_PLEX_HLS_SAMPLE,
          kind: "hls",
          decoder: "web",
        },
      ],
      defaultVariantId: "transcoded",
      durationSec: 20,
      poster: item?.posterUrl ?? "",
      sourcePage: webUrl,
      sourceName: "Plex transcode preview sample",
      licenseLabel: "Preview sample · generated test pattern, not your server",
      licenseUrl: "",
      playSessionId: "preview-plex-transcode",
      itemId,
      serverId,
      resumePositionSec: percent > 4 && percent < 95 ? 6 : 0,
      preview: true,
    };
  }
  const resumePositionSec =
    percent > 4 && percent < 95
      ? Math.round((sample.durationSec * percent) / 100)
      : 0;
  return {
    ...sample,
    titleId: item?.id ?? `plex:${serverId}:${itemId}`,
    title,
    year: item?.year ?? 0,
    url: sample.url,
    kind: "mp4",
    variants: [
      {
        id: "source",
        label: "Source",
        url: sample.url,
        kind: "mp4",
        decoder: "web",
      },
    ],
    defaultVariantId: "source",
    durationSec: sample.durationSec,
    poster: item?.posterUrl ?? "",
    sourcePage: webUrl,
    sourceName: "Plex preview sample",
    licenseLabel: "Preview sample · CC BY 3.0, not from your server",
    playSessionId: undefined,
    itemId,
    serverId,
    resumePositionSec,
    preview: true,
  };
}


function demoProgress(titleId: string): ProgressSummary | undefined {
  const seed = resumeSeeds.find((item) => item.titleId === titleId);
  if (!seed) return undefined;
  const positionSec = seed.positionMin * 60;
  const durationSec = seed.totalMin * 60;
  return {
    episodeId: seed.season !== undefined && seed.episode !== undefined
      ? `episode:demo-${seed.season}-${seed.episode}`
      : null,
    season: seed.season ?? null,
    episode: seed.episode ?? null,
    positionSec,
    durationSec,
    percent: durationSec > 0 ? Math.round((positionSec / durationSec) * 100) : 0,
    updatedAt: DEMO_NOW,
  };
}

function demoSummary(title: Title): ApiTitleSummary {
  return {
    ...title,
    providers: [...title.providers],
    availability: title.availability.map((item) => ({ ...item })),
    inLibrary: demoProfile.myList.includes(title.id),
    progress: demoProgress(title.id),
  };
}

function demoApiProviders(): ApiProvider[] {
  return demoProviders.map((provider, index) => ({
    id: provider.id,
    tmdbProviderId: null,
    name: provider.name,
    slug: provider.id,
    logoPath: null,
    logoUrl: provider.logo,
    displayPriority: index + 1,
    kind: provider.local ? "personal" : "subscription",
    local: provider.local,
    enabled:
      demoProfile.subscribed.includes(provider.id) ||
      demoProfile.localConnected.includes(provider.id),
  }));
}

function demoTitleList(ids: string[]): ApiTitleSummary[] {
  return ids
    .map((id) => titleById(id))
    .filter((title): title is Title => title !== undefined)
    .map(demoSummary);
}

function demoHome(): HomePayload {
  const continueItems = resumeSeeds
    .map((seed) => titleById(seed.titleId))
    .filter((title): title is Title => title !== undefined)
    .map(demoSummary);

  const serviceItems = titles
    .filter((title) =>
      title.providers.some(
        (provider) =>
          demoProfile.subscribed.includes(provider) ||
          demoProfile.localConnected.includes(provider),
      ),
    )
    .map(demoSummary);

  const sections: ApiSection[] = [
    {
      id: "continue",
      title: "Continue watching",
      kind: "continue",
      items: continueItems,
      stale: false,
    },
    {
      id: "trending-today",
      title: "TMDB trending today",
      kind: "poster",
      items: demoTitleList(trendingIds),
      stale: false,
    },
    {
      id: "top-rated-week",
      title: "TMDB top rated this week",
      kind: "top10",
      items: demoTitleList(topTenIds),
      stale: false,
    },
    {
      id: "your-services",
      title: "From your services",
      kind: "service",
      items: serviceItems,
      stale: false,
    },
  ];

  return {
    sections,
    region: "US",
    generatedAt: DEMO_NOW,
    stale: false,
    demo: true,
  };
}

function demoSearch(input: SearchInput): SearchPage {
  const query = input.query.trim().toLowerCase();
  const wantedKind = input.kind;
  const matches = titles.filter((title) => {
    if (wantedKind && title.kind !== wantedKind) return false;
    if (!query) return true;
    const haystack = [
      title.title,
      String(title.year),
      title.synopsis,
      ...title.genres,
      ...title.cast,
      ...title.creators,
    ]
      .join(" ")
      .toLowerCase();
    return haystack.includes(query);
  });

  return {
    query: input.query,
    page: 1,
    totalPages: 1,
    totalResults: matches.length,
    items: matches.map(demoSummary),
    localOnly: true,
    stale: false,
    demo: true,
  };
}

function demoBrowse(input: BrowseInput): BrowsePage {
  const kind = kindForScope(input.kind);
  const label = input.genre ? genreLabel(input.kind, input.genre) : undefined;
  let items = titles.filter((title) => {
    if (title.kind !== kind) return false;
    if (input.service && isProviderId(input.service) && !title.providers.includes(input.service)) {
      return false;
    }
    if (input.year && title.year !== input.year) return false;
    if (label) {
      const wanted = label.toLowerCase();
      if (!title.genres.some((genre) => genre.toLowerCase() === wanted)) return false;
    }
    return true;
  });

  switch (input.sort ?? "popular") {
    case "rating":
      items = [...items].sort((left, right) => right.score - left.score);
      break;
    case "recent":
      items = [...items].sort((left, right) => right.year - left.year);
      break;
    case "title":
      items = [...items].sort((left, right) => left.title.localeCompare(right.title));
      break;
    default:
      items = [...items].sort(
        (left, right) => right.votes - left.votes || right.score - left.score,
      );
  }

  const perPage = Math.min(20, Math.max(6, input.perPage ?? 20));
  const page = Math.min(500, Math.max(1, input.page ?? 1));
  const totalPages = Math.max(1, Math.ceil(items.length / perPage));
  const start = (page - 1) * perPage;
  return {
    items: items.slice(start, start + perPage).map(demoSummary),
    page,
    totalPages,
    totalResults: items.length,
    hasNext: page < totalPages,
    perPage,
    kind: input.kind,
    region: input.region ?? "US",
    source: input.kind === "anime" ? "Demo anime" : "Demo catalogue",
    stale: false,
    demo: true,
  };
}

function demoContinueNext(
  titleId: string,
): ApiNextUp | null {
  const seed = upNextSeeds.find((item) => item.titleId === titleId);
  if (!seed) return null;
  return {
    episodeId: seed.id,
    season: seed.season,
    episode: seed.number,
    name: seed.episodeTitle,
    stillPath: seed.stillPath,
    airDate: null,
  };
}

function demoContinueList(input?: ContinueListInput): ApiContinueEntry[] {
  const includeCompleted = input?.includeCompleted ?? false;
  const limit = Math.min(20, Math.max(1, input?.limit ?? 20));
  const entries = new Map<string, ApiContinueEntry>();
  let order = 0;

  for (const seed of resumeSeeds) {
    const title = titleById(seed.titleId);
    const progress = demoProgress(seed.titleId);
    if (!title || !progress) continue;
    const nextEpisode = demoContinueNext(seed.titleId);
    const completed =
      progress.durationSec > 0 &&
      progress.percent >= (title.kind === "film" ? 90 : 80);
    if (!includeCompleted && completed && !nextEpisode) continue;
    entries.set(title.id, {
      title: demoSummary(title),
      progress,
      nextEpisode,
      totalEpisodes: title.episodeCount ?? 0,
      lastSource: "manual",
      updatedAt: DEMO_NOW - order++ * 3600,
    });
  }

  for (const seed of upNextSeeds) {
    if (entries.has(seed.titleId)) continue;
    const title = titleById(seed.titleId);
    if (!title) continue;
    entries.set(title.id, {
      title: demoSummary(title),
      progress: null,
      nextEpisode: demoContinueNext(seed.titleId),
      totalEpisodes: title.episodeCount ?? 0,
      lastSource: "demo",
      updatedAt: DEMO_NOW - order++ * 3600,
    });
  }

  return [...entries.values()]
    .sort((left, right) => right.updatedAt - left.updatedAt)
    .slice(0, limit);
}

function demoDay(daysAhead: number): { airDate: string; airsAt: number } {
  const date = new Date();
  date.setHours(12, 0, 0, 0);
  date.setDate(date.getDate() + daysAhead);
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return {
    airDate: `${year}-${month}-${day}`,
    airsAt: Math.floor(Date.UTC(year, date.getMonth(), date.getDate()) / 1000),
  };
}

function demoCalendar(input: CalendarInput): CalendarPayload {
  const scheduled: {
    titleId: string;
    season: number;
    episode: number;
    name: string;
    daysAhead: number;
    kind: "next" | "last";
  }[] = [
    { titleId: "arcane", season: 2, episode: 3, name: "Episode 3", daysAhead: 0, kind: "last" },
    { titleId: "severance", season: 2, episode: 4, name: "Woe's Hollow", daysAhead: 1, kind: "next" },
    { titleId: "the-bear", season: 4, episode: 1, name: "Groundhogs", daysAhead: 2, kind: "next" },
    { titleId: "frieren", season: 1, episode: 28, name: "Episode 28", daysAhead: 3, kind: "last" },
    { titleId: "andor", season: 2, episode: 3, name: "Harvest", daysAhead: 4, kind: "next" },
    { titleId: "arcane", season: 2, episode: 4, name: "Paint the Town Blue", daysAhead: 6, kind: "next" },
    { titleId: "frieren", season: 1, episode: 29, name: "Episode 29", daysAhead: 8, kind: "next" },
    { titleId: "breaking-bad", season: 5, episode: 15, name: "Granite State", daysAhead: 10, kind: "next" },
  ];

  const days = Math.min(31, Math.max(1, input.days ?? 7));
  const fromDate = input.from ?? demoDay(0).airDate;
  const toDate = input.to ?? demoDay(days - 1).airDate;
  const entries: ApiCalendarEntry[] = [];

  for (const item of scheduled) {
    const title = titleById(item.titleId);
    if (!title) continue;
    const day = demoDay(item.daysAhead);
    const beyondWindow = day.airDate > toDate;
    entries.push({
      id: `demo:${item.titleId}:${item.kind}:${item.season}:${item.episode}:${day.airDate}`,
      title: demoSummary(title),
      season: item.season,
      episode: item.episode,
      name: item.name,
      overview: "",
      stillPath: title.backdropPath,
      airDate: day.airDate,
      airsAt: day.airsAt,
      kind: item.kind,
      beyondWindow,
    });
  }

  entries.sort(
    (left, right) =>
      Number(left.beyondWindow) - Number(right.beyondWindow) ||
      left.airsAt - right.airsAt ||
      left.title.title.localeCompare(right.title.title),
  );

  return {
    entries,
    windowStart: demoDay(0).airsAt,
    windowEnd: demoDay(days).airsAt,
    fromDate,
    toDate,
    region: input.region ?? "US",
    timezoneOffset: input.timezoneOffsetMinutes ?? 0,
    source: "Demo calendar",
    stale: false,
    demo: true,
  };
}

function demoOfferAvailability(
  title: Title,
  availability: Availability,
  index: number,
): ApiOffer | null {
  const provider = providerById(availability.providerId);
  const monetization: Monetization =
    availability.type === "rent"
      ? "rent"
      : availability.type === "buy"
        ? "buy"
        : "flatrate";
  return {
    id: `demo-offer:${title.id}:${index}`,
    region: "US",
    provider: {
      id: provider.id,
      tmdbProviderId: null,
      name: provider.name,
      slug: provider.id,
      logoPath: null,
      logoUrl: provider.logo,
      displayPriority: index + 1,
      kind: provider.local ? "personal" : "subscription",
      local: provider.local,
      enabled: true,
    },
    monetization,
    quality: null,
    price: null,
    deepLink: `https://www.justwatch.com/us/search?q=${encodeURIComponent(title.title)}`,
    source: "demo",
    confidence: 1,
    observedAt: DEMO_NOW,
    expiresAt: null,
  };
}

function demoLibraryEntry(title: Title): ApiLibraryEntry {
  const progress = demoProgress(title.id);
  const status: LibraryStatus = progress
    ? progress.percent >= 90
      ? "completed"
      : "watching"
    : "planned";
  return {
    titleId: title.id,
    status,
    rating: null,
    favorite: false,
    notes: null,
    addedAt: DEMO_NOW - 86_400,
    updatedAt: DEMO_NOW,
    lastActivityAt: progress ? DEMO_NOW : null,
    title: demoSummary(title),
    progress,
  };
}

function demoDetail(id: string): ApiTitleDetail {
  const title = titleById(id) ?? titles[0];
  if (!title) throw new Error("The demo catalogue is empty.");
  const builtin = title.id === PLAYBACK_FILM_ID;

  const seasonCount = title.seasonCount ?? (title.kind === "film" ? 0 : 1);
  const seasons: ApiSeasonSummary[] = Array.from({ length: seasonCount }, (_, index) => ({
    seasonNumber: index + 1,
    name: `Season ${index + 1}`,
    overview: "",
    posterPath: null,
    airDate: null,
    episodeCount:
      title.id === "breaking-bad"
        ? breakingBadEpisodes.filter((episode) => episode.season === index + 1).length
        : 0,
  }));

  const credits: ApiCredit[] = [
    ...title.creators.map((name, index) => ({
      id: `creator-${index}`,
      name,
      role: "Creator",
      character: null,
      profilePath: null,
    })),
    ...title.cast.map((name, index) => ({
      id: `cast-${index}`,
      name,
      role: "Actor",
      character: null,
      profilePath: null,
    })),
  ];

  const offers = title.availability
    .map((item, index) => demoOfferAvailability(title, item, index))
    .filter((offer): offer is ApiOffer => offer !== null);

  const recommendations = titles
    .filter(
      (candidate) =>
        candidate.id !== title.id &&
        candidate.genres.some((genre) => title.genres.includes(genre)),
    )
    .slice(0, 6)
    .map(demoSummary);

  const seed = upNextSeeds.find((item) => item.titleId === title.id);

  return {
    ...demoSummary(title),
    originalTitle: title.title,
    tagline: null,
    seasons,
    credits,
    videos: [],
    externalIds: builtin
      ? [
          {
            source: "internetarchive",
            id: "night-of-the-living-dead-1968_202508",
            primary: true,
          },
        ]
      : [{ source: "tmdb", id: String(title.tmdbId), primary: true }],
    offers,
    recommendations,
    library: demoProfile.myList.includes(title.id) ? demoLibraryEntry(title) : null,
    nextUp: seed
      ? {
          episodeId: seed.id,
          season: seed.season,
          episode: seed.number,
          name: seed.episodeTitle,
          stillPath: seed.stillPath,
          airDate: null,
        }
      : null,
    stale: false,
    lastCheckedAt: null,
    demo: !builtin,
  };
}

function demoSeasonDetail(titleId: string, season: number): ApiSeasonDetail {
  const episodes =
    titleId === "breaking-bad"
      ? breakingBadEpisodes
          .filter((episode) => episode.season === season)
          .map((episode, index) => ({
            id: `episode:demo-${season}-${episode.number}-${index}`,
            titleId,
            season: episode.season,
            number: episode.number,
            name: episode.title,
            overview: "",
            stillPath: null,
            airDate: episode.airDate ?? null,
            runtimeMin: episode.runtimeMin ?? null,
            special: false,
            watched: demoProfile.watchedEpisodes.includes(
              episodeKey(titleId, episode.season, episode.number),
            ),
          }))
      : [];

  return {
    titleId,
    seasonNumber: season,
    name: `Season ${season}`,
    overview: "",
    posterPath: null,
    airDate: null,
    episodes,
    stale: false,
  };
}

function demoLibrary(): ApiLibraryEntry[] {
  return demoProfile.myList
    .map((id) => titleById(id))
    .filter((title): title is Title => title !== undefined)
    .map(demoLibraryEntry);
}

function demoLibraryUpsert(input: LibraryUpsertInput): ApiLibraryEntry {
  const title = titleById(input.titleId) ?? titles[0];
  if (!title) throw new Error("The demo catalogue is empty.");
  return {
    ...demoLibraryEntry(title),
    status: input.status,
    rating: input.rating ?? null,
    favorite: input.favorite ?? false,
    notes: input.notes ?? null,
  };
}

function demoProgressSet(input: ProgressSetInput): ProgressSummary {
  const durationSec = Math.max(0, input.durationSec);
  const positionSec = durationSec > 0
    ? Math.min(Math.max(0, input.positionSec), durationSec)
    : Math.max(0, input.positionSec);
  return {
    episodeId: input.episodeId ?? null,
    season: null,
    episode: null,
    positionSec,
    durationSec,
    percent: durationSec > 0 ? Math.round((positionSec / durationSec) * 100) : 0,
    updatedAt: DEMO_NOW,
  };
}

function demoHistory(): ApiHistoryEntry[] {
  const entries: ApiHistoryEntry[] = [];
  for (const [index, entry] of demoProfile.history.entries()) {
    const title = titleById(entry.titleId);
    if (!title) continue;
    const episode = demoHistoryEpisode(entry);
    entries.push({
      id: entry.id,
      titleId: title.id,
      episodeId: episode?.id ?? null,
      title: demoSummary(title),
      episode,
      watchedAt: DEMO_NOW - index * 86_400,
      positionSec: 0,
      durationSec: 0,
      completed: entry.kind === "finished",
      origin: "manual",
    });
  }
  return entries;
}

function demoHistoryEpisode(entry: DemoHistoryEntry): ApiHistoryEntry["episode"] {
  const match = /S(\d+)\s*E(\d+)/i.exec(entry.detail);
  if (!match) return null;
  const season = Number(match[1]);
  const number = Number(match[2]);
  return {
    id: `episode:demo-${season}-${number}`,
    season,
    number,
    name: entry.detail,
  };
}
