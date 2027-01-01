import {
  describeApiError,
  offerOpen,
  openExternalUrl,
  type OfferOpenResult,
} from "../api";
import { hasBackend } from "../ipc";
import { browserTabRequestedNotice } from "../open-tab";
import {
  hostOf,
  isAllowedOfferUrl,
  isProviderSearchUrl,
  type OfferTarget,
} from "../offers";
import { app } from "./app.svelte";

/**
 * Hand a paid-service offer to the browser.
 *
 * The backend path goes through `offer_open`, which revalidates the URL in
 * Rust before anything opens. With no backend, an allowed https URL opens
 * directly. Neither path embeds or plays the service.
 */
export async function openOfferTarget(
  target: OfferTarget,
  titleId: string,
): Promise<void> {
  if (!isAllowedOfferUrl(target.url)) {
    app.showNotice({
      tone: "warning",
      title: "That link is not allowed",
      body: "Marquee only opens verified https links for streaming services and JustWatch.",
    });
    return;
  }

  if (
    target.kind === "search" &&
    !isProviderSearchUrl(target.provider.id, target.url)
  ) {
    app.showNotice({
      tone: "warning",
      title: "That search link is not allowed",
      body: "The provider search link does not match the service it names.",
    });
    return;
  }

  if (!hasBackend()) {
    openExternalUrl(target.url);
    announceOpened(target, hostOf(target.url) ?? "the service", target.url);
    return;
  }

  let result: OfferOpenResult;
  try {
    result = await offerOpen({
      titleId,
      providerId: target.provider.id,
      offerLink: target.url,
      kind: target.kind,
    });
  } catch (error) {
    app.showNotice({
      tone: "warning",
      title: "The link could not open",
      body: describeApiError(error),
    });
    return;
  }

  announceOpened(target, result.displayHost, result.url);
}

function announceOpened(target: OfferTarget, displayHost: string, url: string): void {
  const notice = browserTabRequestedNotice(
    displayHost,
    url,
    "Marquee does not play paid services.",
  );
  app.showNotice({
    tone: "info",
    title: target.label,
    ...notice,
  });
}
