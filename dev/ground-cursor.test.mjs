// Run: node --test dev/ground-cursor.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import { GroundCursor, destination } from "../web/gui/ground-cursor.js";
import { bearingDistance } from "../web/gui/target-summary.js";

const DEGREE = Math.PI / 180;
const NOWHERE = { lat: null, lon: null, heading: null };

function near(actual, expected, tolerance, what) {
  assert.ok(Math.abs(actual - expected) <= tolerance, `${what}: ${actual}, not ${expected}`);
}

test("The destination lies at the bearing and distance asked for", () => {
  for (const degrees of [0, 45, 90, 179, -120]) {
    const there = destination(53, 5, degrees * DEGREE, 4000);
    const { bearing, distance } = bearingDistance(53, 5, there.lat, there.lon);
    near(bearing, degrees * DEGREE, 1e-6, "bearing");
    near(distance, 4000, 0.01, "distance");
  }
});

test("The cursor stays on its spot while the boat sails towards it", () => {
  const cursor = new GroundCursor(0, 1000, { lat: 53, lon: 5, heading: 0 });
  const ahead = destination(53, 5, 0, 400);
  const place = cursor.from({ ...ahead, heading: 0 });
  near(place.distance, 600, 0.01, "distance");
  near(place.relativeBearing, 0, 1e-6, "bearing");
});

test("The cursor stays on its spot while the boat turns", () => {
  const cursor = new GroundCursor(30 * DEGREE, 1000, { lat: 53, lon: 5, heading: 0 });
  const place = cursor.from({ lat: 53, lon: 5, heading: 20 * DEGREE });
  near(place.relativeBearing, 10 * DEGREE, 1e-6, "bearing");
});

test("With only a heading the cursor keeps its true bearing", () => {
  const cursor = new GroundCursor(30 * DEGREE, 1000, { ...NOWHERE, heading: 0 });
  const place = cursor.from({ ...NOWHERE, heading: 20 * DEGREE });
  near(place.relativeBearing, 10 * DEGREE, 1e-6, "bearing");
  assert.equal(place.distance, 1000);
});

test("Without a heading the cursor stays relative to the bow", () => {
  const cursor = new GroundCursor(30 * DEGREE, 1000, NOWHERE);
  assert.deepEqual(cursor.from(NOWHERE), { relativeBearing: 30 * DEGREE, distance: 1000 });
});

test("The cursor takes to the ground once the position is known", () => {
  const cursor = new GroundCursor(0, 1000, NOWHERE);
  cursor.from({ lat: 53, lon: 5, heading: 0 });
  const place = cursor.from({ ...destination(53, 5, 0, 400), heading: 0 });
  near(place.distance, 600, 0.01, "distance");
});

test("The cursor is back on its spot after the position was lost for a while", () => {
  const cursor = new GroundCursor(0, 1000, { lat: 53, lon: 5, heading: 0 });
  assert.equal(cursor.from({ ...NOWHERE, heading: 0 }).distance, 1000);
  const place = cursor.from({ ...destination(53, 5, 0, 400), heading: 0 });
  near(place.distance, 600, 0.01, "distance");
});
