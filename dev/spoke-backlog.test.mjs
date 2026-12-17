// Run: node --test dev/spoke-backlog.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SpokeBacklog,
  MAX_LATENESS_MS,
  RESYNC_AFTER_MS,
} from "../web/gui/spoke-backlog.js";

// The radar's clock runs an hour behind this browser's
const SKEW = 3600 * 1000;
const START = 1_765_939_200_000;

test("Spokes that come as quickly as ever are drawn, whatever the clocks say", () => {
  const backlog = new SpokeBacklog();
  for (let t = START; t < START + 5000; t += 50) {
    assert.equal(backlog.isLate(t - SKEW, t + 20), false);
  }
});

test("What piled up while the page was frozen is dropped until it is current", () => {
  const backlog = new SpokeBacklog();
  for (let t = START; t < START + 2000; t += 50) backlog.isLate(t - SKEW, t);

  // Frozen for 30 s, then the 30 s of spokes arrive within a second
  const thaw = START + 32000;
  const late = [];
  for (let t = START + 2000; t < thaw; t += 50) {
    late.push(backlog.isLate(t - SKEW, thaw + (t - START - 2000) / 30));
  }
  assert.ok(late.every(Boolean), "the backlog is dropped");
  assert.equal(backlog.isLate(thaw + 1050 - SKEW, thaw + 1050), false, "live again");
});

test("A spoke without a time is drawn", () => {
  assert.equal(new SpokeBacklog().isLate(undefined, START), false);
});

test("A replay starting over is not a backlog", () => {
  const backlog = new SpokeBacklog();
  backlog.isLate(START, START);
  backlog.isLate(START + 60000, START + 60000);
  assert.equal(backlog.isLate(START, START + 60050), false);
});

test("A clock that jumps ahead holds up the picture only for a while", () => {
  const backlog = new SpokeBacklog();
  backlog.isLate(START, START);
  // The browser's clock is set 5 minutes ahead
  const jump = 5 * 60 * 1000;
  let t = START + 50;
  for (; t < START + 50 + RESYNC_AFTER_MS; t += 50) {
    assert.equal(backlog.isLate(t, t + jump), true);
  }
  assert.equal(backlog.isLate(t, t + jump), false);
  assert.equal(backlog.isLate(t + 50, t + 50 + jump), false);
  assert.ok(MAX_LATENESS_MS < RESYNC_AFTER_MS);
});
