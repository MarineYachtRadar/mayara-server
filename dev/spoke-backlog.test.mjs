// Run: node --test dev/spoke-backlog.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SpokeBacklog,
  serverClockOffset,
  MAX_LATENESS_MS,
  RESYNC_AFTER_MS,
  CLOCK_SAMPLES,
} from "../web/gui/spoke-backlog.js";

// The server's clock runs an hour behind this browser's
const OFFSET = -3600 * 1000;
const START = 1_765_939_200_000;

function judge(offset = OFFSET) {
  const backlog = new SpokeBacklog();
  backlog.setOffset(offset);
  return backlog;
}

test("The clock difference is read from the quickest of the status replies", async () => {
  // Round trips of 300, 40 and 900 ms; the server reads its clock half way
  const trips = [300, 40, 900];
  let clock = START;
  let calls = 0;
  const now = () => clock;
  const fetchStatus = async () => {
    const trip = trips[calls++];
    clock += trip / 2;
    const time = clock + OFFSET + (trip === 40 ? 0 : 150);
    clock += trip / 2;
    return { time };
  };

  assert.equal(await serverClockOffset(fetchStatus, now), OFFSET);
  assert.equal(calls, CLOCK_SAMPLES);
});

test("A server that does not tell its time gives no clock difference", async () => {
  assert.equal(await serverClockOffset(async () => ({ settingsStored: true })), null);
  assert.equal(await serverClockOffset(async () => null), null);
});

test("Spokes up to two seconds late are drawn", () => {
  const backlog = judge();
  const sent = START + OFFSET;
  assert.equal(backlog.isLate(sent, START + 30), false);
  assert.equal(backlog.isLate(sent, START + MAX_LATENESS_MS), false);
  assert.equal(backlog.isLate(sent, START + MAX_LATENESS_MS + 1), true);
  assert.equal(MAX_LATENESS_MS, 2000);
});

test("What piled up while the page was frozen is dropped until it is current", () => {
  const backlog = judge();
  // Frozen for 30 s, then the 30 s of spokes arrive within a second
  const thaw = START + 30000;
  for (let t = START; t < thaw - MAX_LATENESS_MS; t += 50) {
    const arrival = thaw + (t - START) / 30;
    assert.equal(backlog.isLate(t + OFFSET, arrival), true);
  }
  assert.equal(backlog.isLate(thaw + 1000 + OFFSET, thaw + 1020), false, "live again");
  assert.equal(backlog.wantsResync(thaw + 1020), false);
});

test("Until the clock difference is known, and without a spoke time, spokes are drawn", () => {
  assert.equal(new SpokeBacklog().isLate(START - 60000, START), false);
  assert.equal(judge().isLate(undefined, START), false);
});

test("Late spokes for a while ask for the clocks to be compared again", () => {
  const backlog = judge();
  // The server's clock was just set back a minute
  const jump = 60000;
  let now = START;
  for (; now < START + RESYNC_AFTER_MS; now += 50) {
    assert.equal(backlog.isLate(now + OFFSET - jump, now), true);
    assert.equal(backlog.wantsResync(now), false);
  }
  backlog.isLate(now + OFFSET - jump, now);
  assert.equal(backlog.wantsResync(now), true);

  backlog.resync(OFFSET - jump);
  assert.equal(backlog.isLate(now + 50 + OFFSET - jump, now + 50), false);
  assert.equal(backlog.wantsResync(now + 50), false);
});

test("A link that stays slower than two seconds is drawn after a resync", () => {
  const backlog = judge();
  const delay = 3000;
  let now = START;
  for (; now <= START + RESYNC_AFTER_MS; now += 50) backlog.isLate(now - delay + OFFSET, now);
  assert.equal(backlog.wantsResync(now), true);

  // The clocks still agree: the lateness is the link's
  backlog.resync(OFFSET);
  for (let t = now; t < now + 2000; t += 50) {
    assert.equal(backlog.isLate(t - delay + OFFSET, t), false);
  }
  // A backlog on top of it is still dropped
  assert.equal(backlog.isLate(now - delay - 10000 + OFFSET, now + 2000), true);
});
