// Run: node --test dev/ais-age.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { aisTimeoutMs, silentAisVessels } from "../web/gui/ais-age.js";

const KNOT = 1852 / 3600;
const MINUTE = 60_000;

test("a vessel under way may stay silent for three minutes", () => {
  assert.equal(aisTimeoutMs(3 * KNOT), 3 * MINUTE);
  assert.equal(aisTimeoutMs(12 * KNOT), 3 * MINUTE);
});

test("a slow vessel or one of unknown speed may stay silent for seven", () => {
  assert.equal(aisTimeoutMs(0), 7 * MINUTE);
  assert.equal(aisTimeoutMs(2.9 * KNOT), 7 * MINUTE);
  assert.equal(aisTimeoutMs(undefined), 7 * MINUTE);
  assert.equal(aisTimeoutMs(null), 7 * MINUTE);
});

test("only vessels silent for longer than their speed allows are named", () => {
  const now = 1_000_000_000;
  const heard = (ago) => now - ago;
  const vessels = new Map([
    ["under-way-fresh", { sog: 5, lastSeen: heard(3 * MINUTE) }],
    ["under-way-silent", { sog: 5, lastSeen: heard(3 * MINUTE + 1) }],
    ["anchored-fresh", { sog: 0, lastSeen: heard(7 * MINUTE) }],
    ["anchored-silent", { sog: 0, lastSeen: heard(7 * MINUTE + 1) }],
    ["unknown-speed", { lastSeen: heard(5 * MINUTE) }],
  ]);

  assert.deepEqual(silentAisVessels(vessels, now), [
    "under-way-silent",
    "anchored-silent",
  ]);
});
