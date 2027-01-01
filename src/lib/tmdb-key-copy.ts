import type { TmdbKeyStatus } from "./api";

export function saveKeyMessage(key: TmdbKeyStatus): string {
  return key.source === null
    ? "The key was saved, but TMDB is not usable yet. Check the key and try Test."
    : "Key saved. Live data is now on.";
}

export function clearKeyMessage(key: TmdbKeyStatus): string {
  if (key.source === null) return "Key cleared. Using the demo catalogue.";
  return {
    own: "Key cleared. You still use your own key.",
    server: "Key cleared. This server's key is used instead.",
    host: "Key cleared. The key set by this server's host is used instead.",
  }[key.source];
}

export function keyResultAnnouncement(key: TmdbKeyStatus): string {
  return key.source === null ? "Using the demo catalogue." : "Live TMDB data is available.";
}

export function keyKindLabel(kind: string | null): string {
  return kind === "read_token" ? "v4 read token" : "v3 API key";
}

export function keyStatusLabel(key: TmdbKeyStatus): string {
  if (key.source === null) {
    return key.ownSaved || key.serverSaved ? "Saved key is not usable" : "No key stored";
  }
  const owner = {
    own: "Your key",
    server: "This server's key",
    host: "Set by this server's host",
  }[key.source];
  return `${owner} · ${keyKindLabel(key.kind)}`;
}
