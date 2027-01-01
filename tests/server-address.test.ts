import test from "node:test";
import assert from "node:assert/strict";

import { isPrivateHostInput, tidyServerAddress } from "../src/lib/server-address.ts";

const tidied: [string, string][] = [
  ["jellyfin.example.com", "https://jellyfin.example.com"],
  ["192.168.1.20:8096", "http://192.168.1.20:8096"],
  ["  nas:8096  ", "http://nas:8096"],
  ["[fd00::5]:8096", "http://[fd00::5]:8096"],
  ["[2001:4860:4860::8888]:8096", "https://[2001:4860:4860::8888]:8096"],
  ["https://media.example.com/web/#/home", "https://media.example.com"],
  ["https://media.example.com/jellyfin/web/index.html#/login?x=1", "https://media.example.com/jellyfin"],
  ["http://192.168.1.20:8096/web", "http://192.168.1.20:8096"],
];

for (const [typed, expected] of tidied) {
  test(`${JSON.stringify(typed)} becomes ${expected}`, () => {
    assert.equal(tidyServerAddress(typed), expected);
  });
}

const unchanged = [
  "",
  "https://media.example.com/jellyfin",
  "https://media.example.com/webserver",
  "https://media.example.com/?api_key=secret",
  "https://media.example.com/web/?api_key=secret",
  "https://media.example.com/web/#token=secret",
  "https://media.example.com/?return=/web",
  "https://user:secret@media.example.com/web/",
  "ftp://media.example.com/web/",
  "//media.example.com/web/",
];

for (const address of unchanged) {
  test(`${JSON.stringify(address)} is left for the server to judge`, () => {
    assert.equal(tidyServerAddress(address), address);
  });
}

test("IPv6 addresses are private only in the private ranges", () => {
  const inPrivateRanges = ["[::1]", "[fc00::1]", "[fdff::1]", "[fe80::1]", "[::ffff:192.168.1.2]", "[ff02::1]"];
  for (const host of inPrivateRanges) assert.ok(isPrivateHostInput(host), host);
  for (const host of ["[2606:4700::1]:8096", "[2001:4860::8888]", "[3fff::1]"]) {
    assert.ok(!isPrivateHostInput(host), host);
  }
});
