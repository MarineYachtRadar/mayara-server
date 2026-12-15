// Run: node --test dev/tracking.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { blockedTrackingActions, trackingUnavailableReason, zoneEnabledChecked } from "../web/gui/tracking.js";

const CONTROL = {
  descriptions: {
    0: "Available",
    1: "CPA/TCPA unavailable: no speed and course over ground",
    2: "Unavailable: no GPS position",
    3: "Unavailable: no true heading",
    4: "Unavailable: no GPS position or true heading",
  },
};

const reason = (value) => trackingUnavailableReason({ targetTracking: { value } }, CONTROL);

test("Tracking is unavailable from value 2 on, for the reason the control gives", () => {
  assert.equal(reason(0), null);
  assert.equal(reason(1), null, "missing motion costs CPA/TCPA only");
  assert.equal(reason(2), "Unavailable: no GPS position");
  assert.equal(reason(4), "Unavailable: no GPS position or true heading");
});

test("Before the radar has said anything, nothing is blocked", () => {
  assert.equal(trackingUnavailableReason({}, CONTROL), null);
  assert.equal(trackingUnavailableReason({ targetTracking: {} }, CONTROL), null);
  assert.deepEqual(blockedTrackingActions({}, null), {
    guardZone1: false,
    guardZone2: false,
    dopplerAutoTrack: false,
    acquire: false,
  });
});

test("Without tracking, nothing can be switched on", () => {
  const values = {
    guardZone1: { enabled: false },
    dopplerAutoTrack: { value: 0 },
  };
  assert.deepEqual(blockedTrackingActions(values, "Unavailable: no true heading"), {
    guardZone1: true,
    guardZone2: true,
    dopplerAutoTrack: true,
    acquire: true,
  });
});

test("What is already on can still be switched off", () => {
  const values = {
    guardZone1: { enabled: true },
    guardZone2: { enabled: false },
    dopplerAutoTrack: { value: 1 },
  };
  const blocked = blockedTrackingActions(values, "Unavailable: no GPS position");
  assert.equal(blocked.guardZone1, false);
  assert.equal(blocked.guardZone2, true);
  assert.equal(blocked.dopplerAutoTrack, false);
  assert.equal(blocked.acquire, true);
});

test("A tick given to a zone that is off is withdrawn when tracking goes", () => {
  const values = {
    guardZone1: { enabled: false },
    guardZone2: { enabled: true },
  };
  const blocked = blockedTrackingActions(values, "Unavailable: no GPS position");
  assert.equal(zoneEnabledChecked(blocked.guardZone1, true), false, "not saved as enabled");
  assert.equal(zoneEnabledChecked(blocked.guardZone2, true), true, "still on, so it can be switched off");
  assert.equal(zoneEnabledChecked(false, false), false);
});
