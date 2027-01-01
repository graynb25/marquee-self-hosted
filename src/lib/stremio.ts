import {
  ApiCallError,
  openExternalUrl,
  stremioAddonOpen,
  type StremioStreamItem,
} from "./api";
import { hasBackend } from "./ipc";

/**
 * Small Stremio helpers. Rust owns manifest validation, stream mapping and
 * playback plans. The WebView never supplies a playback URL and never passes
 * an externalUrl to the player. Handoff links open in the browser only.
 */

export function stremioHostOf(raw: string): string | null {
  try {
    return normalizeHost(new URL(raw).hostname);
  } catch {
    return null;
  }
}

export function validateStremioManifestUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (trimmed.length === 0) return "Enter the addon manifest URL.";
  if (trimmed.length > 2048) return "That manifest URL is too long.";
  if (/[\s\u0000-\u001F\u007F]/.test(trimmed)) {
    return "A manifest URL cannot contain spaces or control characters.";
  }
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return "That manifest URL is not valid. Paste the full https manifest link.";
  }
  if (url.protocol !== "https:") return "An addon manifest URL must use https.";
  if (url.username.length > 0 || url.password.length > 0) {
    return "A manifest URL cannot include a username or password.";
  }
  if (url.port.length > 0) {
    return "A manifest URL must use the default https port.";
  }
  const host = normalizeHost(url.hostname);
  if (host.length === 0) return "A manifest URL needs a host.";
  if (isPrivateStremioHost(host)) {
    return "That manifest host is private. Addons must live on a public host.";
  }
  return null;
}

export function stremioQualityLabel(item: StremioStreamItem): string {
  const name = item.name.trim();
  if (name.length > 0) return name;
  if (item.kind) return item.kind.toUpperCase();
  return item.playable ? "Stream" : "Web link";
}

export function stremioHasSubtitles(item: StremioStreamItem): boolean {
  return item.subtitles.length > 0;
}

export function isStremioHandoff(item: StremioStreamItem): boolean {
  return !item.playable && typeof item.externalUrl === "string" && item.externalUrl.length > 0;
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
  const host = normalizeHost(url.hostname);
  if (host.length === 0 || isPrivateStremioHost(host)) return false;
  return true;
}

/**
 * Open a Stremio handoff link in the browser. Playable media URLs from an
 * addon never open here. The backend path calls the Rust opener command so
 * the allowlist check stays in Rust. With no backend, window.open is the fallback.
 */
export async function openStremioExternalUrl(
  addonId: string,
  rawUrl: string,
): Promise<{ url: string; displayHost: string }> {
  const trimmed = rawUrl.trim();
  if (!isPublicHttpsUrl(trimmed)) {
    throw new ApiCallError({
      code: "EXT_INVALID",
      message: "That addon link is not a public https link. It was not opened.",
      diagnosticsId: "stremio-handoff",
    });
  }
  if (!hasBackend()) {
    openExternalUrl(trimmed);
    return { url: trimmed, displayHost: stremioHostOf(trimmed) ?? "the addon service" };
  }
  return stremioAddonOpen(addonId, trimmed);
}

function normalizeHost(host: string): string {
  return host.trim().toLowerCase().replace(/\.$/, "");
}

function isPrivateStremioHost(rawHost: string): boolean {
  const host = normalizeHost(rawHost);
  if (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "local" ||
    host.endsWith(".local")
  ) {
    return true;
  }
  if (host === "[::1]" || host === "::1") return true;
  if (/^127\./.test(host)) return true;
  if (/^10\./.test(host)) return true;
  if (/^192\.168\./.test(host)) return true;
  if (/^169\.254\./.test(host)) return true;
  if (/^172\.(1[6-9]|2\d|3[01])\./.test(host)) return true;
  if (/^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(host)) return true;
  if (!host.includes(".")) return true;
  return false;
}
