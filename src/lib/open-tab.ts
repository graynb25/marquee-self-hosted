export interface ReservedTab {
  open(url: string): boolean;
  closeUnused(): void;
}

export interface BrowserTabLink {
  href: string;
  label: string;
}

export interface BrowserTabNotice {
  body: string;
  link?: BrowserTabLink;
}

/**
 * Return the address for a fallback link in a notice, or null for anything
 * that is not a plain http or https address.
 */
export function browserTabFallbackUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  const trimmed = url.trim();
  if (trimmed.length === 0) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "https:" && parsed.protocol !== "http:") return null;
  return trimmed;
}

/**
 * Build the notice for a link handed to the browser. window.open with
 * noopener reports null even when a tab opens, so the notice never claims a
 * tab opened. It says a tab was requested and carries the address as a
 * visible fallback link when the address is http or https.
 */
export function browserTabRequestedNotice(
  displayHost: string,
  url?: string | null,
  detail?: string,
): BrowserTabNotice {
  const base = `A browser tab was requested for ${displayHost}.`;
  const body = detail ? `${base} ${detail}` : base;
  const href = browserTabFallbackUrl(url);
  if (!href) return { body };
  return { body, link: { href, label: `Open ${displayHost}` } };
}

export function reserveTab(): ReservedTab | null {
  const tab = window.open("", "_blank");
  if (!tab) return null;
  tab.opener = null;
  let used = false;
  const closeUnused = (): void => {
    if (!used) tab.close();
  };
  return {
    open(url) {
      if (tab.closed) return false;
      try {
        const link = tab.document.createElement("a");
        link.href = url;
        link.rel = "noreferrer";
        tab.document.body.append(link);
        link.click();
        used = true;
      } catch {
        closeUnused();
      }
      return used;
    },
    closeUnused,
  };
}
