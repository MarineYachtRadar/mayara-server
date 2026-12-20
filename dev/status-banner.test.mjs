// Run: node --test dev/status-banner.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { BannerDismissal } from "../web/gui/status-banner.js";

const NO_NAV = "No SignalK navigation yet";
const NAV_LOST = "SignalK navigation lost";

test("A message is shown until it is closed", () => {
  const dismissal = new BannerDismissal();

  assert.equal(dismissal.shown(NO_NAV), NO_NAV);
});

test("A closed message stays away while the problem lasts", () => {
  const dismissal = new BannerDismissal();
  dismissal.shown(NO_NAV);

  dismissal.close(NO_NAV);

  assert.equal(dismissal.shown(NO_NAV), null);
  assert.equal(dismissal.shown(NO_NAV), null);
});

test("A different message is shown after one was closed", () => {
  const dismissal = new BannerDismissal();
  dismissal.close(NO_NAV);

  assert.equal(dismissal.shown(NAV_LOST), NAV_LOST);
});

test("A closed problem that comes back after it cleared is shown again", () => {
  const dismissal = new BannerDismissal();
  dismissal.close(NO_NAV);
  dismissal.shown(null);

  assert.equal(dismissal.shown(NO_NAV), NO_NAV);
});
