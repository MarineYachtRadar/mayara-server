// Run: node --test dev/spoke-processor.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SpokeProcessorFactory,
  SpokeProcessingMode,
} from "../web/gui/spoke_processor.js";

const LEGEND = { lowReturn: 1, mediumReturn: 2, strongReturn: 3, specialStart: 16 };
const SPOKES = 2048;

function fillAfterGap(sparseSpokes) {
  const buffer = new Uint8Array(SPOKES);
  const fill = SpokeProcessorFactory.create(
    SpokeProcessingMode.FILL,
    SPOKES,
    LEGEND,
    sparseSpokes
  );
  fill.processSpoke(buffer, { angle: 100, data: new Uint8Array([1]) }, SPOKES, 1);
  fill.processSpoke(buffer, { angle: 108, data: new Uint8Array([2]) }, SPOKES, 1);
  return Array.from(buffer.subarray(101, 109));
}

test("Fill repeats a spoke over the angles a sparse radar skipped", () => {
  assert.deepEqual(fillAfterGap(true), Array(8).fill(2));
});

test("Fill keeps the last sweep where a radar that sends every spoke lost some", () => {
  assert.deepEqual(fillAfterGap(false), [0, 0, 0, 0, 0, 0, 0, 2]);
});

// The legend of a DRS4D-NXT: Doppler from 174, trails from 222.
const NXT_LEGEND = {
  lowReturn: 19,
  mediumReturn: 57,
  strongReturn: 114,
  specialStart: 173,
  historyStart: 222,
};
const DOPPLER = 180;
const TRAIL = 230;

// The rows after several revolutions of Smooth, each sweep sending `values`
// around angle 100 and nothing elsewhere.
function smoothed(values) {
  const buffer = new Uint8Array(SPOKES);
  const smooth = SpokeProcessorFactory.create(
    SpokeProcessingMode.SMOOTH,
    SPOKES,
    NXT_LEGEND,
    false
  );
  for (let sweep = 0; sweep < 8; sweep++) {
    for (let angle = 0; angle < SPOKES; angle++) {
      smooth.updateRotationTracking(angle, SPOKES);
      const data = new Uint8Array([values[angle - 100] ?? 0]);
      smooth.processSpoke(buffer, { angle, data }, SPOKES, 1);
    }
  }
  return Array.from(buffer.subarray(100, 100 + values.length));
}

test("Smooth keeps Doppler and trail colors", () => {
  assert.deepEqual(smoothed([DOPPLER]), [DOPPLER]);
  assert.deepEqual(smoothed([TRAIL]), [TRAIL]);
  const solid = [150, 150, DOPPLER, TRAIL, 150, 150];
  assert.deepEqual(smoothed(solid).slice(2, 4), [DOPPLER, TRAIL]);
});

test("Smooth takes Doppler as a solid neighbor and a trail as none", () => {
  const [, besideDoppler] = smoothed([DOPPLER, 100, DOPPLER]);
  const [, besideTrail] = smoothed([TRAIL, 100, TRAIL]);
  assert.equal(besideDoppler, 120);
  assert.equal(besideTrail, 40);
});
