import test from "node:test";
import assert from "node:assert/strict";

import {
  clearKeyMessage,
  keyResultAnnouncement,
  keyStatusLabel,
  saveKeyMessage,
} from "../src/lib/tmdb-key-copy.ts";

const none = { source: null, kind: null, ownSaved: false, serverSaved: false };
const own = { source: "own", kind: "api_key", ownSaved: true, serverSaved: true } as const;
const server = { source: "server", kind: "read_token", ownSaved: false, serverSaved: true } as const;
const host = { source: "host", kind: "api_key", ownSaved: false, serverSaved: false } as const;

test("a cleared key says what is used now", () => {
  assert.equal(clearKeyMessage(none), "Key cleared. Using the demo catalogue.");
  assert.equal(clearKeyMessage(own), "Key cleared. You still use your own key.");
  assert.equal(clearKeyMessage(server), "Key cleared. This server's key is used instead.");
  assert.match(clearKeyMessage(host), /set by this server's host/);
});

test("a saved key reports live data, and an unusable one keeps the warning", () => {
  assert.equal(saveKeyMessage(own), "Key saved. Live data is now on.");
  assert.match(saveKeyMessage(none), /not usable yet/);
});

test("the announcement follows the key in use", () => {
  assert.equal(keyResultAnnouncement(host), "Live TMDB data is available.");
  assert.equal(keyResultAnnouncement(none), "Using the demo catalogue.");
});

test("the label says whose key is in use", () => {
  assert.equal(keyStatusLabel(none), "No key stored");
  assert.equal(keyStatusLabel({ ...none, ownSaved: true }), "Saved key is not usable");
  assert.equal(keyStatusLabel(own), "Your key · v3 API key");
  assert.equal(keyStatusLabel(server), "This server's key · v4 read token");
  assert.equal(keyStatusLabel(host), "Set by this server's host · v3 API key");
});
