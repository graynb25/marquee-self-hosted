import {
  ApiCallError,
  extensionOpen,
  extensionOpenLink,
  type PstreamPickerStream,
  openExternalUrl,
} from "./api";
import { hasBackend, isWebBackend } from "./ipc";

export function pstreamQualityLabel(item: PstreamPickerStream): string {
  const kind = item.kind.toUpperCase();
  return `${kind} Stream ${item.streamIndex + 1}`;
}

export function pstreamHasSubtitles(item: PstreamPickerStream): boolean {
  return item.hasCaptions && item.captions.length > 0;
}

export function pstreamNeedsProxyLabel(item: PstreamPickerStream): boolean {
  return item.needsProxy;
}

export function isPublicHttpsUrl(raw: string): boolean {
  let url: URL;
  try {
    url = new URL(raw.trim());
  } catch {
    return false;
  }
  if (url.protocol !== "https:") return false;
  if (url.username.length > 0 || url.password.length > 0) return false;
  if (url.port.length > 0) return false;
  const host = url.hostname.trim().toLowerCase();
  if (host.length === 0) return false;
  if (host === "localhost" || host.endsWith(".localhost")) return false;
  return true;
}

export interface PstreamExternalOpen {
  extensionId: string;
  embedIndex: number;
  tmdbId: number;
  type: "movie" | "series";
  season?: number | null;
  episode?: number | null;
  imdbId?: string | null;
  /** The picked embed URL. Only the desktop and preview paths use it. */
  externalUrl: string;
}

/**
 * Open one source link in the browser. In web mode the page sends the
 * extension id, the title ids and the embed index only, and the web
 * backend re-resolves the link in Rust and returns it for the browser to
 * open. On desktop the existing URL shape goes to the Tauri command,
 * which opens it and validates again in Rust. With no backend, a public
 * https URL opens directly as the preview fallback.
 */
export async function openPstreamExternalUrl(
  input: PstreamExternalOpen,
): Promise<{ url: string; displayHost: string }> {
  if (isWebBackend()) {
    return extensionOpenLink({
      extensionId: input.extensionId,
      tmdbId: input.tmdbId,
      type: input.type,
      season: input.season ?? null,
      episode: input.episode ?? null,
      imdbId: input.imdbId ?? null,
      embedIndex: input.embedIndex,
    });
  }
  const trimmed = input.externalUrl.trim();
  if (!isPublicHttpsUrl(trimmed)) {
    throw new ApiCallError({
      code: "EXT_INVALID",
      message: "That source link is not a public https link. It was not opened.",
      diagnosticsId: "pstream-handoff",
    });
  }
  if (!hasBackend()) {
    openExternalUrl(trimmed);
    let displayHost = "the source service";
    try {
      displayHost = new URL(trimmed).hostname;
    } catch {
      // Keep the fallback host. Rust validates on desktop.
    }
    return { url: trimmed, displayHost };
  }
  return extensionOpen(input.extensionId, trimmed);
}
