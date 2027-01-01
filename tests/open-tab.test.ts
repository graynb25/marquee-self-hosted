import test from "node:test";
import assert from "node:assert/strict";

import {
  browserTabFallbackUrl,
  browserTabRequestedNotice,
  reserveTab,
} from "../src/lib/open-tab.ts";

function browserWith(click: () => void) {
  const link = { href: "", rel: "", click };
  const tab = {
    opener: {} as unknown,
    closed: false,
    close: () => void (tab.closed = true),
    document: { createElement: () => link, body: { append: () => {} } },
  };
  Object.defineProperty(globalThis, "window", { value: { open: () => tab }, configurable: true });
  return { tab, link };
}

test("the opened page gets no opener and no referrer, and stays open", () => {
  const { tab, link } = browserWith(() => {});
  const reserved = reserveTab();
  assert.equal(reserved?.open("https://jf/"), true);
  reserved?.closeUnused();
  assert.deepEqual([tab.opener, tab.closed], [null, false]);
  assert.deepEqual([link.href, link.rel], ["https://jf/", "noreferrer"]);
});

test("a tab that never opened a page is closed", () => {
  const { tab } = browserWith(() => {});
  reserveTab()?.closeUnused();
  assert.equal(tab.closed, true);
});

test("a tab that cannot open the page is closed", () => {
  const { tab } = browserWith(() => {
    throw new Error("blocked");
  });
  assert.equal(reserveTab()?.open("https://jf/"), false);
  assert.equal(tab.closed, true);
});

test("a tab the person closed is not reported as opened", () => {
  const { tab } = browserWith(() => {});
  const reserved = reserveTab();
  tab.close();
  assert.equal(reserved?.open("https://jf/"), false);
});

test("a browser tab notice says a tab was requested and links to the address", () => {
  const notice = browserTabRequestedNotice(
    "jellyfin.example",
    "https://jellyfin.example/web/",
    "Marquee does not play paid services.",
  );
  assert.equal(
    notice.body,
    "A browser tab was requested for jellyfin.example. Marquee does not play paid services.",
  );
  assert.deepEqual(notice.link, {
    href: "https://jellyfin.example/web/",
    label: "Open jellyfin.example",
  });
});

test("a browser tab notice never claims the tab opened", () => {
  const notice = browserTabRequestedNotice("media.example", "http://192.168.1.10:8096/web/");
  assert.match(notice.body, /^A browser tab was requested/);
  assert.ok(!/(opened|is opening)/i.test(notice.body));
  assert.equal(notice.link?.href, "http://192.168.1.10:8096/web/");
});

test("a browser tab notice only links to http or https addresses", () => {
  for (const unsafe of [
    "javascript:alert(1)",
    "data:text/html,hello",
    "file:///etc/passwd",
    "not a url",
    "",
    "   ",
    null,
    undefined,
  ]) {
    assert.equal(browserTabFallbackUrl(unsafe), null, `${String(unsafe)} must not be a link`);
    const notice = browserTabRequestedNotice("the service", unsafe);
    assert.equal(notice.link, undefined);
    assert.equal(notice.body, "A browser tab was requested for the service.");
  }
});
