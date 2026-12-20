// Run: node --test dev/spoke-backlog.test.mjs

import { test, mock } from "node:test";
import assert from "node:assert/strict";
import {
  SpokeBacklog,
  ClockReader,
  dropLateSpokes,
  serverClockOffset,
  MAX_LATENESS_MS,
  RESYNC_AFTER_MS,
  CLOCK_SAMPLES,
  CLOCK_RETRIES,
  CLOCK_RETRY_MS,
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

// Late spokes for long enough to ask for a resync, on a link `delay` slow
function slowLink(backlog, delay) {
  let now = START;
  for (; !backlog.wantsResync(now); now += 50) backlog.isLate(now - delay + OFFSET, now);
  return now;
}

test("A link that got quick again does not let a later backlog through", () => {
  const backlog = judge();
  let now = slowLink(backlog, 3000);
  backlog.resync(OFFSET);
  backlog.isLate(now - 3000 + OFFSET, now);

  now += 50;
  assert.equal(backlog.isLate(now + OFFSET, now), false, "quick again");
  // A four second freeze is now more than two seconds late again
  assert.equal(backlog.isLate(now + 50 + OFFSET, now + 4050), true);
});

test("A resync whose clock reading failed keeps the old difference and draws", () => {
  const backlog = judge();
  const now = slowLink(backlog, 60000);
  backlog.resync(null);
  assert.equal(backlog.isLate(now - 60000 + OFFSET, now), false);
  assert.equal(backlog.isLate(now + 50 - 60000 + OFFSET, now + 50), false);
});

function reader(replies) {
  const backlog = new SpokeBacklog();
  const waits = [];
  let calls = 0;
  const fetchStatus = async () => replies(calls++);
  const clock = new ClockReader(backlog, fetchStatus, (run, ms) => waits.push({ run, ms }));
  return { backlog, clock, waits, calls: () => calls };
}

test("A clock reading that failed is tried again, a few times, ever less often", async () => {
  const { backlog, clock, waits } = reader(() => null);
  await clock.read();
  for (let i = 0; i < CLOCK_RETRIES; i++) {
    assert.equal(waits.length, i + 1);
    assert.equal(waits[i].ms, CLOCK_RETRY_MS * 2 ** i);
    await waits[i].run();
  }
  assert.equal(waits.length, CLOCK_RETRIES, "then it gives up");
  assert.equal(backlog.isLate(START - 60000, START), false, "and judges nothing");
});

test("A clock reading that succeeds on a retry starts judging spokes", async () => {
  const { backlog, clock, waits } = reader((call) => (call < 1 ? null : { time: Date.now() }));
  await clock.read();
  await waits[0].run();
  const now = Date.now();
  assert.equal(backlog.isLate(now - 60000, now), true);
});

test("A server that answers without a time is not asked again", async () => {
  const { clock, waits, calls } = reader(() => ({ settingsStored: true }));
  await clock.read();
  assert.equal(waits.length, 0);
  assert.equal(calls(), 1);
});

test("A server clock an hour ahead or behind is judged alike", async () => {
  for (const offset of [3600 * 1000, -3600 * 1000]) {
    let clock = START;
    const now = () => clock;
    const fetchStatus = async () => {
      clock += 20;
      const time = clock + offset;
      clock += 20;
      return { time };
    };
    const backlog = new SpokeBacklog();
    backlog.setOffset(await serverClockOffset(fetchStatus, now));

    const sent = clock + offset;
    assert.equal(backlog.isLate(sent, clock + 100), false, `${offset}: on time`);
    assert.equal(backlog.isLate(sent, clock + MAX_LATENESS_MS + 100), true, `${offset}: late`);
    assert.equal(backlog.wantsResync(clock + MAX_LATENESS_MS + 100), false);
  }
});

test("Spokes from the future are drawn, and a while of them has the clocks compared again", () => {
  const backlog = judge();
  // The server's clock was just set a minute forward
  const jump = 60000;
  let now = START;
  for (; now < START + RESYNC_AFTER_MS; now += 50) {
    assert.equal(backlog.isLate(now + OFFSET + jump, now), false);
    assert.equal(backlog.wantsResync(now), false);
  }
  backlog.isLate(now + OFFSET + jump, now);
  assert.equal(backlog.wantsResync(now), true);

  backlog.resync(OFFSET + jump);
  assert.equal(backlog.isLate(now + 50 + OFFSET + jump, now + 50), false);
  assert.equal(backlog.wantsResync(now + 50), false);
  // A backlog on the new clock is dropped again
  assert.equal(backlog.isLate(now + OFFSET + jump - 30000, now + 100), true);
});

test("The browser's own timer schedules the retry of a failed clock reading", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    let calls = 0;
    const clock = new ClockReader(new SpokeBacklog(), async () => {
      calls++;
      return null;
    });
    await clock.read();
    assert.equal(calls, CLOCK_SAMPLES > 0 ? 1 : 0);
    mock.timers.tick(CLOCK_RETRY_MS);
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(calls, 2, "tried again");
  } finally {
    mock.timers.reset();
  }
});

// Records the readings asked of it instead of reading a clock
function clockSpy() {
  const reads = [];
  return { reads, read: (resync) => reads.push(resync) };
}

for (const [name, sign, dropped] of [["late", -1, true], ["early", 1, false]]) {
  test(`A while of ${name} spokes asks the viewer for a new clock reading`, () => {
    const backlog = judge();
    const clock = clockSpy();
    const shift = sign * 60000;
    let now = START;
    for (; now < START + RESYNC_AFTER_MS; now += 50) {
      assert.equal(dropLateSpokes(backlog, clock, now + OFFSET + shift, now), dropped);
    }
    assert.deepEqual(clock.reads, [], "not yet");
    dropLateSpokes(backlog, clock, now + OFFSET + shift, now);
    assert.deepEqual(clock.reads, [true]);
  });
}

test("After a while of late spokes they are drawn without waiting for the clock reading", () => {
  const backlog = judge();
  const clock = clockSpy();
  // The server's clock was set back a minute, and the status never answers
  const shift = -60000;
  let now = START;
  for (; now < START + RESYNC_AFTER_MS; now += 50) {
    assert.equal(dropLateSpokes(backlog, clock, now + OFFSET + shift, now), true);
  }
  for (const end = now + 2000; now < end; now += 50) {
    assert.equal(dropLateSpokes(backlog, clock, now + OFFSET + shift, now), false);
  }
  assert.deepEqual(clock.reads, [true], "the clocks are still compared, once");
});

test("Spokes on time ask for no clock reading", () => {
  const backlog = judge();
  const clock = clockSpy();
  for (let now = START; now < START + 2 * RESYNC_AFTER_MS; now += 50) {
    assert.equal(dropLateSpokes(backlog, clock, now + OFFSET - 100, now), false);
  }
  assert.deepEqual(clock.reads, []);
});
