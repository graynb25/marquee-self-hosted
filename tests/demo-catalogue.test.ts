import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";

(globalThis as { __APP_VERSION__?: string }).__APP_VERSION__ = "test";

registerHooks({
  resolve(specifier, context, next) {
    if (specifier.endsWith(".svg")) {
      return { url: "data:text/javascript,export default ''", shortCircuit: true };
    }
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      !/\.[a-z0-9]+$/i.test(specifier) &&
      context.parentURL
    ) {
      const base = new URL(specifier, context.parentURL);
      for (const ext of [".ts", ".js", "/index.ts"]) {
        const candidate = new URL(base.href + ext);
        if (existsSync(fileURLToPath(candidate))) {
          return { url: candidate.href, shortCircuit: true };
        }
      }
    }
    return next(specifier, context);
  },
});

const api = await import("../src/lib/api.ts");

const message =
  "This title is not in the demo catalogue. Turn on live TMDB data in Settings to open or add it.";

function assertDemoTitleMissing(error: unknown): boolean {
  assert.ok(error instanceof api.ApiCallError, "expected ApiCallError");
  assert.equal(error.code, "DEMO_TITLE_MISSING");
  assert.equal(error.diagnosticsId, "demo-catalogue");
  assert.equal(error.message, message);
  return true;
}

for (const id of ["not-a-demo-title", ""]) {
  test(`titleDetail rejects unknown or empty demo id ${JSON.stringify(id)}`, async () => {
    await assert.rejects(() => api.titleDetail({ id }), assertDemoTitleMissing);
  });

  test(`libraryUpsert rejects unknown or empty demo id ${JSON.stringify(id)}`, async () => {
    await assert.rejects(
      () => api.libraryUpsert({ titleId: id, status: "planned" }),
      assertDemoTitleMissing,
    );
  });
}

test("titleDetail returns the requested known demo titles and the built-in film", async () => {
  const dune = await api.titleDetail({ id: "dune-part-two" });
  assert.equal(dune.id, "dune-part-two");
  assert.equal(dune.title, "Dune: Part Two");
  assert.equal(dune.kind, "film");
  assert.equal(dune.demo, true);

  const breakingBad = await api.titleDetail({ id: "breaking-bad" });
  assert.equal(breakingBad.id, "breaking-bad");
  assert.equal(breakingBad.title, "Breaking Bad");
  assert.equal(breakingBad.kind, "series");
  assert.equal(breakingBad.demo, true);

  const film = await api.titleDetail({ id: "builtin:night-of-the-living-dead-1968" });
  assert.equal(film.id, "builtin:night-of-the-living-dead-1968");
  assert.equal(film.title, "Night of the Living Dead");
  assert.equal(film.kind, "film");
  assert.equal(film.demo, false);
  assert.equal(film.externalIds[0]?.source, "internetarchive");
});

test("libraryUpsert returns the requested known demo title fields and the built-in film", async () => {
  const entry = await api.libraryUpsert({ titleId: "breaking-bad", status: "watching" });
  assert.equal(entry.titleId, "breaking-bad");
  assert.equal(entry.status, "watching");
  assert.equal(entry.title.id, "breaking-bad");
  assert.equal(entry.title.title, "Breaking Bad");

  const film = await api.libraryUpsert({
    titleId: "builtin:night-of-the-living-dead-1968",
    status: "planned",
  });
  assert.equal(film.titleId, "builtin:night-of-the-living-dead-1968");
  assert.equal(film.status, "planned");
  assert.equal(film.title.id, "builtin:night-of-the-living-dead-1968");
  assert.equal(film.title.title, "Night of the Living Dead");
});
